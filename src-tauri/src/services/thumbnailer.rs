//! Generates small preview thumbnails for the pre-import grid.
//!
//! Strategy (a `Thumbnailer` with platform backends, sequenced so each dep earns
//! its keep):
//! - **macOS**: shell the OS built-ins — `sips` for still images (JPEG/PNG/TIFF/
//!   HEIC/RAW, all via ImageIO) and `qlmanage -t` (Quick Look) for video. Full
//!   coverage, zero extra crates.
//! - **All platforms (and the macOS fallback)**: the pure-Rust `image` crate for
//!   JPEG/PNG/TIFF/WebP/GIF/BMP, with EXIF orientation applied via `kamadak-exif`.
//! - **All platforms**: for camera RAW (CR2/CR3/NEF/ARW/RAF/RW2/ORF/DNG…), the
//!   largest JPEG preview embedded in the file is extracted and decoded — pure
//!   Rust, no RAW decoder, so RAW gets real thumbnails off macOS too.
//! - **Windows**: whatever the pure-Rust paths can't render (HEIC, video) falls
//!   back to the Shell thumbnail API (`IShellItemImageFactory`), which delegates
//!   to the registered OS thumbnail handlers — video via Media Foundation, HEIC
//!   when the HEIF Image Extensions are installed. Same thumbnails Explorer shows.
//! - Anything still unrendered (HEIC/video off macOS without the above, or a RAW
//!   with no embedded preview) → a placeholder result (`data_url: None`) that the
//!   UI renders as a typed tile.
//!
//! Results are cached on disk keyed by an identity that a hit can prove: path,
//! mtime, size, filesystem identity, and a bounded head/tail fingerprint of the
//! bytes (see `cache_key`), so re-scans are instant but a replaced file never
//! shows the previous photo.

use std::{
    collections::HashMap,
    fs,
    io::{Cursor, Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    sync::{LazyLock, Mutex},
    time::{SystemTime, UNIX_EPOCH},
};

#[cfg(target_os = "macos")]
use std::{
    process::Command,
    time::{Duration, Instant},
};

use base64::{engine::general_purpose::STANDARD, Engine as _};
use serde::Serialize;
use sha1::{Digest, Sha1};

/// Max thumbnail edge in pixels (aspect-preserving fit).
pub const MAX_PX: u32 = 256;
/// Maximum edge for inspection previews; native renderers never expose originals.
pub const MAX_PREVIEW_PX: u32 = 2560;
const MAX_PREVIEW_OUTPUT_BYTES: u64 = 16 * 1024 * 1024;

#[derive(Debug, Clone, Serialize)]
pub struct ThumbResult {
    /// Source file path, echoed back so the UI can map results.
    pub path: String,
    /// `data:<mime>;base64,...` thumbnail, or `None` when no backend rendered it.
    pub data_url: Option<String>,
    /// Thumbnail pixel dimensions; 0 for a placeholder.
    pub width: u32,
    pub height: u32,
}

fn cache_dir() -> Result<PathBuf, String> {
    let dir = if let Some(path) = std::env::var_os("IMMICH_SHUTTLE_DATA_DIR") {
        PathBuf::from(path).join("thumbnails")
    } else {
        let base = dirs::data_local_dir()
            .ok_or_else(|| "Could not resolve local data directory".to_string())?;
        base.join("immich-shuttle").join("thumbnails")
    };
    fs::create_dir_all(&dir).map_err(|e| format!("Could not create thumbnail cache dir: {e}"))?;
    Ok(dir)
}

/// Max total bytes retained in the on-disk thumbnail cache. Thumbnails are
/// <=256px JPEG/PNG tiles (tens of KB each), so this budget holds many thousands
/// of them while bounding disk use across long sessions and repeated scans.
const CACHE_MAX_BYTES: u64 = 256 * 1024 * 1024;

/// Best-effort maintenance: evict the oldest cached thumbnails until the cache
/// is back under `CACHE_MAX_BYTES`. Called at startup so the cache can't grow
/// without bound. All I/O errors are swallowed — a cache hiccup must never block
/// an app or a scan.
pub fn prune_cache() {
    if let Ok(dir) = cache_dir() {
        let _pruning = CACHE_PRUNE_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let active = IN_FLIGHT_CACHE_FILES
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        #[cfg(target_os = "macos")]
        prune_stale_ql_scratch_dirs(&dir);
        prune_dir_to_size_excluding(&dir, CACHE_MAX_BYTES, &active);
    }
}

/// Delete the oldest files (by mtime) in `dir` until its total size is at most
/// `max_bytes`. No-op when already under budget.
#[cfg(test)]
fn prune_dir_to_size(dir: &Path, max_bytes: u64) {
    prune_dir_to_size_excluding(dir, max_bytes, &HashMap::new());
}

fn prune_dir_to_size_excluding(dir: &Path, max_bytes: u64, protected: &HashMap<PathBuf, usize>) {
    let Ok(read) = fs::read_dir(dir) else {
        return;
    };
    let mut entries: Vec<(std::time::SystemTime, u64, PathBuf)> = read
        .filter_map(|e| e.ok())
        .filter_map(|e| {
            let meta = e.metadata().ok()?;
            if !meta.is_file() || protected.contains_key(&e.path()) {
                return None;
            }
            Some((meta.modified().ok()?, meta.len(), e.path()))
        })
        .collect();

    let total: u64 = entries.iter().map(|(_, len, _)| len).sum();
    if total <= max_bytes {
        return;
    }

    // Oldest first, so freshly generated (likely still-visible) tiles survive.
    entries.sort_by_key(|(mtime, _, _)| *mtime);
    let mut to_free = total - max_bytes;
    for (_, len, path) in entries {
        if to_free == 0 {
            break;
        }
        if fs::remove_file(&path).is_ok() {
            to_free = to_free.saturating_sub(len);
        }
    }
}

/// Cache entries currently being read or written. Pruning excludes these paths
/// so it cannot unlink a thumbnail another worker is still using.
static IN_FLIGHT_CACHE_FILES: LazyLock<Mutex<HashMap<PathBuf, usize>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
static CACHE_PRUNE_LOCK: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));

struct CacheFileGuard {
    paths: [PathBuf; 2],
}

impl CacheFileGuard {
    fn new(paths: [PathBuf; 2]) -> Self {
        let mut active = IN_FLIGHT_CACHE_FILES
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        for path in &paths {
            *active.entry(path.clone()).or_default() += 1;
        }
        Self { paths }
    }
}

impl Drop for CacheFileGuard {
    fn drop(&mut self) {
        let mut active = IN_FLIGHT_CACHE_FILES
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        for path in &self.paths {
            let remove = match active.get_mut(path) {
                Some(count) => {
                    *count = count.saturating_sub(1);
                    *count == 0
                }
                None => false,
            };
            if remove {
                active.remove(path);
            }
        }
    }
}

/// Pruning is serialized with cache-file registration. Holding the active-path
/// lock through deletion prevents a new writer from appearing between the
/// protected-path snapshot and the directory scan.
fn prune_cache_after_write(dir: &Path) {
    let _pruning = CACHE_PRUNE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let active = IN_FLIGHT_CACHE_FILES
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    prune_dir_to_size_excluding(dir, CACHE_MAX_BYTES, &active);
}

/// Quick Look renders into hidden cache-local scratch directories. A normal
/// return cleans them with `TempDirGuard`; recover leftovers from an aborted
/// process once they are old enough that they cannot belong to a live command.
#[cfg(target_os = "macos")]
const QUICK_LOOK_SCRATCH_MAX_AGE: Duration = Duration::from_secs(5 * 60);

#[cfg(target_os = "macos")]
fn prune_stale_ql_scratch_dirs(dir: &Path) {
    prune_ql_scratch_dirs_older_than(dir, QUICK_LOOK_SCRATCH_MAX_AGE);
}

#[cfg(target_os = "macos")]
fn prune_ql_scratch_dirs_older_than(dir: &Path, max_age: Duration) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let now = std::time::SystemTime::now();
    for entry in entries.filter_map(Result::ok) {
        let path = entry.path();
        let is_ql_scratch = entry
            .file_name()
            .to_str()
            .is_some_and(|name| name.starts_with(".ql-"));
        let is_stale_dir = entry.file_type().is_ok_and(|kind| kind.is_dir())
            && entry
                .metadata()
                .ok()
                .and_then(|metadata| metadata.modified().ok())
                .and_then(|modified| now.duration_since(modified).ok())
                .is_some_and(|age| age >= max_age);
        if is_ql_scratch && is_stale_dir {
            let _ = fs::remove_dir_all(path);
        }
    }
}

/// Bytes sampled from each end of a source file for the cache-key fingerprint.
/// 64 KiB per end covers every container header (EXIF/IFD/preview offsets) and
/// the trailing entropy-coded data, so an in-place rewrite is caught while a
/// lookup on a 100 MB RAW still costs two short reads.
const CACHE_FINGERPRINT_WINDOW: u64 = 64 * 1024;

/// The contract a cache hit has to honour: the entry was rendered from *these
/// bytes*. Path+mtime+length cannot promise that — `cp -p`, a restore tool, or
/// removable media with coarse mtimes and reused DCIM names all hand back the
/// same triple for different content, and the grid the user picks uploads from
/// would then show the previous photo while the import sends the current one.
/// So the key also commits to:
/// - the filesystem identity of the name (unix `st_dev`+`st_ino`; on Windows
///   the stable `MetadataExt` surface, i.e. creation time + attributes, since
///   volume serial and file index are still unstable), which changes when the
///   name is re-pointed at a different file, and
/// - a bounded head/tail fingerprint, which changes when the same inode is
///   rewritten in place with same-length bytes.
///
/// `None` means the identity could not be read. The caller must then render
/// without publishing anything: a weaker key could be served later to a request
/// that would have built a strong one, which is exactly the stale-tile bug.
fn cache_key(path: &Path, max: u32) -> Option<String> {
    // One open handle serves the stat and both window reads, so no component of
    // the key can be read from a different file than the others.
    let file = fs::File::open(path).ok()?;
    let metadata = file.metadata().ok()?;
    let size = metadata.len();

    let mut hasher = Sha1::new();
    // Version tag: entries keyed by the old path+mtime+size scheme cannot be
    // proven to match their source, so they must not be reachable any more.
    hasher.update(b"thumb-v2:");
    hasher.update(path.to_string_lossy().as_bytes());
    hasher.update(b":");
    hasher.update(unix_nanos(metadata.modified().ok()?).to_le_bytes());
    hasher.update(b":");
    hasher.update(size.to_le_bytes());
    hasher.update(b":");
    hasher.update(max.to_le_bytes());
    hasher.update(b":");
    file_identity(&metadata, &mut hasher);
    hasher.update(b":");
    hash_source_edges(&file, size, &mut hasher)?;
    Some(
        hasher
            .finalize()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect(),
    )
}

/// Signed nanoseconds from the epoch: a pre-1970 mtime (some cameras, some
/// restore tools) must still yield a usable key instead of an uncacheable file.
fn unix_nanos(time: SystemTime) -> i128 {
    match time.duration_since(UNIX_EPOCH) {
        Ok(d) => d.as_nanos() as i128,
        Err(before) => -(before.duration().as_nanos() as i128),
    }
}

/// Mix in the platform's notion of *which file* this name resolves to.
#[cfg(unix)]
fn file_identity(metadata: &fs::Metadata, hasher: &mut Sha1) {
    use std::os::unix::fs::MetadataExt;
    hasher.update(metadata.dev().to_le_bytes());
    hasher.update(metadata.ino().to_le_bytes());
}

#[cfg(windows)]
fn file_identity(metadata: &fs::Metadata, hasher: &mut Sha1) {
    use std::os::windows::fs::MetadataExt;
    hasher.update(metadata.creation_time().to_le_bytes());
    hasher.update(metadata.file_attributes().to_le_bytes());
}

#[cfg(not(any(unix, windows)))]
fn file_identity(_metadata: &fs::Metadata, _hasher: &mut Sha1) {}

/// Fingerprint the head and tail of `file` into `hasher`. Files of at most two
/// windows are hashed whole; larger ones read exactly two windows, never the
/// whole file. One buffer is allocated and reused for both ends.
fn hash_source_edges(file: &fs::File, size: u64, hasher: &mut Sha1) -> Option<()> {
    if size <= 2 * CACHE_FINGERPRINT_WINDOW {
        let mut buf = vec![0u8; size as usize];
        return hash_window(file, 0, &mut buf, hasher);
    }
    let mut buf = vec![0u8; CACHE_FINGERPRINT_WINDOW as usize];
    hash_window(file, 0, &mut buf, hasher)?;
    hash_window(file, size - CACHE_FINGERPRINT_WINDOW, &mut buf, hasher)
}

/// Read up to `buf.len()` bytes at `offset` and hash them with the count that
/// was actually read, so a source truncated mid-lookup cannot produce the same
/// digest as a whole one. A read error makes the source uncacheable (`None`)
/// rather than silently weakening the key.
fn hash_window(file: &fs::File, offset: u64, buf: &mut [u8], hasher: &mut Sha1) -> Option<()> {
    let mut handle = file;
    handle.seek(SeekFrom::Start(offset)).ok()?;
    let mut filled = 0usize;
    while filled < buf.len() {
        match handle.read(&mut buf[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => return None,
        }
    }
    hasher.update((filled as u64).to_le_bytes());
    hasher.update(&buf[..filled]);
    Some(())
}

fn ext_lower(path: &Path) -> String {
    path.extension()
        .map(|e| e.to_string_lossy().to_lowercase())
        .unwrap_or_default()
}

fn is_video_ext(ext: &str) -> bool {
    matches!(ext, "mp4" | "mov" | "m4v" | "avi" | "mkv")
}

/// Camera RAW extensions whose embedded JPEG preview we extract off macOS
/// (macOS renders these natively via `sips`).
fn is_raw_ext(ext: &str) -> bool {
    matches!(
        ext,
        "cr2"
            | "cr3"
            | "nef"
            | "nrw"
            | "arw"
            | "srf"
            | "sr2"
            | "raf"
            | "rw2"
            | "orf"
            | "dng"
            | "pef"
            | "rwl"
            | "raw"
            | "3fr"
            | "erf"
            | "kdc"
            | "mrw"
            | "iiq"
            | "cap"
            | "mef"
    )
}

/// The reason a thumbnail request produced its result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ThumbnailOutcome {
    Ok,
    Unsupported,
    Cancelled,
    Failed(String),
}

/// Where a thumbnail's pixels came from: an existing cache entry, or a fresh
/// render of the source.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ThumbnailSource {
    Cache,
    Rendered,
}

fn placeholder(path_str: &str) -> ThumbResult {
    ThumbResult {
        path: path_str.to_string(),
        data_url: None,
        width: 0,
        height: 0,
    }
}

/// Generate (or fetch from cache) a thumbnail and report why it produced a placeholder.
///
/// The thumbnail itself never errors: any failure yields a placeholder so one bad
/// file cannot break a batch.
pub(crate) fn thumbnail_with_outcome(path_str: &str, max: u32) -> (ThumbResult, ThumbnailOutcome) {
    let (result, outcome, _) = thumbnail_with_source(path_str, max);
    (result, outcome)
}

/// Same as `thumbnail_with_outcome`, plus where the pixels came from. Callers
/// only need the result; the provenance exists so tests can prove that a
/// `Cache` answer really implies the source bytes are unchanged.
fn thumbnail_with_source(
    path_str: &str,
    max: u32,
) -> (ThumbResult, ThumbnailOutcome, ThumbnailSource) {
    let max = max.clamp(1, MAX_PREVIEW_PX);
    let path = Path::new(path_str);
    if !path.is_file() {
        return (
            placeholder(path_str),
            ThumbnailOutcome::Failed("path_not_file".to_string()),
            ThumbnailSource::Rendered,
        );
    }

    let cache = match cache_dir() {
        Ok(d) => d,
        Err(reason) => {
            return (
                placeholder(path_str),
                ThumbnailOutcome::Failed(format!("cache_dir: {reason}")),
                ThumbnailSource::Rendered,
            );
        }
    };
    // No key means no provable identity (see `cache_key`). Render into a
    // single-use scratch slot and delete it: publishing under a weaker key
    // would let a later request with a readable identity be answered from it.
    let key = cache_key(path, max);
    let uncacheable = key.is_none();
    let slot = key.unwrap_or_else(|| format!("uncacheable-{}", uuid::Uuid::new_v4()));
    let jpg = cache.join(format!("{slot}.jpg"));
    let png = cache.join(format!("{slot}.png"));

    let cache_files = CacheFileGuard::new([jpg.clone(), png.clone()]);
    let (file, wrote_cache, generation_outcome) = if jpg.is_file() {
        (Some(jpg.clone()), false, None)
    } else if png.is_file() {
        (Some(png.clone()), false, None)
    } else {
        let generated = generate(path, max, &jpg, &png);
        let outcome = generated.is_none().then(|| {
            if is_supported_format(&ext_lower(path)) {
                ThumbnailOutcome::Failed(format!("renderer_failed_for_{}", ext_lower(path)))
            } else {
                ThumbnailOutcome::Unsupported
            }
        });
        (generated, true, outcome)
    };
    let source = if wrote_cache {
        ThumbnailSource::Rendered
    } else {
        ThumbnailSource::Cache
    };

    // Fully read the cache file before allowing post-write pruning to remove it.
    let decode_result = file.as_deref().map(|file| {
        // Snapshot (mtime, len) before decoding so the self-heal delete below
        // can tell whether `file` is still the entry that failed to decode.
        // Without this, the delete races an atomic publish: it is
        // unsynchronized (unlike pruning, which goes through
        // `IN_FLIGHT_CACHE_FILES` / `CACHE_PRUNE_LOCK`), so two overlapping
        // readers of the same corrupt entry could otherwise have one delete
        // a good file a third worker published in the gap.
        let identity_before = cache_file_identity(file);
        match to_result(path_str, file) {
            Ok(r) => Ok(r),
            // A legacy truncated entry (written before atomic publish, or from a
            // process that crashed mid-write) must not be served as a "hit"
            // forever; delete it so the next request regenerates it cleanly --
            // but only if it's still the same file we failed to decode.
            Err(reason) => {
                if cache_file_identity(file) == identity_before {
                    let _ = fs::remove_file(file);
                }
                Err(reason)
            }
        }
    });
    drop(cache_files);
    if uncacheable {
        let _ = fs::remove_file(&jpg);
        let _ = fs::remove_file(&png);
    } else if wrote_cache && file.is_some() {
        prune_cache_after_write(&cache);
    }

    match decode_result {
        Some(Ok(result)) => (result, ThumbnailOutcome::Ok, source),
        Some(Err(reason)) => (
            placeholder(path_str),
            ThumbnailOutcome::Failed(format!("cache_entry_decode: {reason}")),
            source,
        ),
        None => (
            placeholder(path_str),
            generation_outcome.unwrap_or_else(|| {
                ThumbnailOutcome::Failed("thumbnail_generation_failed".to_string())
            }),
            source,
        ),
    }
}

fn is_supported_format(ext: &str) -> bool {
    let portable = matches!(
        ext,
        "jpg" | "jpeg" | "png" | "tif" | "tiff" | "webp" | "gif" | "bmp"
    );
    // Video and HEIF decode through the platform codecs, which Linux lacks.
    let platform = cfg!(any(target_os = "macos", windows))
        && matches!(ext, "mp4" | "mov" | "m4v" | "avi" | "mkv" | "heic" | "heif");
    portable || is_raw_ext(ext) || platform
}

fn to_result(path_str: &str, file: &Path) -> Result<ThumbResult, String> {
    let source = fs::File::open(file).map_err(|e| e.to_string())?;
    let len = source.metadata().map_err(|e| e.to_string())?.len();
    if len > MAX_PREVIEW_OUTPUT_BYTES {
        return Err("preview_output_too_large".to_string());
    }
    let mut bytes = Vec::with_capacity(len as usize);
    source
        .take(MAX_PREVIEW_OUTPUT_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    if bytes.len() as u64 > MAX_PREVIEW_OUTPUT_BYTES {
        return Err("preview_output_too_large".to_string());
    }
    let (width, height) = image::ImageReader::new(Cursor::new(&bytes))
        .with_guessed_format()
        .map_err(|e| e.to_string())?
        .into_dimensions()
        .map_err(|e| e.to_string())?;
    if width == 0 || height == 0 || width > MAX_PREVIEW_PX || height > MAX_PREVIEW_PX {
        return Err("preview_output_dimensions_exceed_limit".to_string());
    }
    let mime = if file.extension().map(|e| e == "png").unwrap_or(false) {
        "image/png"
    } else {
        "image/jpeg"
    };
    let data_url = format!("data:{};base64,{}", mime, STANDARD.encode(&bytes));
    Ok(ThumbResult {
        path: path_str.to_string(),
        data_url: Some(data_url),
        width,
        height,
    })
}

/// Cheap identity of a cache file for detecting whether it was replaced
/// in place between two stats: (mtime, length). Used by `thumbnail()` to
/// confirm a decode-failed entry is still the one it read before deleting
/// it, so a slow failing reader cannot unlink a good file a faster
/// concurrent writer atomically published in the meantime.
fn cache_file_identity(file: &Path) -> Option<(SystemTime, u64)> {
    let meta = fs::metadata(file).ok()?;
    Some((meta.modified().ok()?, meta.len()))
}

/// Try the available backends in order; return the produced cache file, if any.
// `png` is only consumed by the macOS Quick Look path; off macOS the portable
// `image` backend writes JPEG only, leaving it intentionally unused.
#[cfg_attr(not(target_os = "macos"), allow(unused_variables))]
fn generate(path: &Path, max: u32, jpg: &Path, png: &Path) -> Option<PathBuf> {
    let ext = ext_lower(path);

    #[cfg(target_os = "macos")]
    {
        if is_video_ext(&ext) {
            if generate_qlmanage(path, max, png) {
                return Some(png.to_path_buf());
            }
        } else if generate_sips(path, max, jpg) {
            return Some(jpg.to_path_buf());
        }
    }

    // Camera RAW: pull the largest embedded JPEG preview (CR2/CR3/NEF/ARW/RAF/…),
    // before the portable decoder so a TIFF-based RAW (e.g. DNG) isn't misread.
    if is_raw_ext(&ext) && generate_with_raw_preview(path, max, jpg) {
        return Some(jpg.to_path_buf());
    }

    // Portable backend (primary off macOS, fallback on macOS): still images only.
    if !is_video_ext(&ext) && generate_with_image(path, max, jpg) {
        return Some(jpg.to_path_buf());
    }

    // Windows-native fallback: the Shell thumbnail provider handles HEIC, video,
    // and anything else Explorer can thumbnail (no bundled codec required).
    #[cfg(windows)]
    {
        if generate_with_shell(path, max, jpg) {
            return Some(jpg.to_path_buf());
        }
    }

    None
}

/// Bounds the buffer `generate_with_shell` allocates for the bitmap a
/// third-party shell thumbnail handler hands back. `IShellItemImageFactory`
/// is only *asked* for `max`x`max`; a handler that ignores the requested
/// `SIZE` and returns a full-resolution frame would otherwise drive an
/// unbounded `vec![0u8; w*h*4]` on any of the eight concurrent preview
/// workers. Returns `None` for a non-positive dimension, a dimension over
/// `MAX_THUMBNAIL_DECODE_DIMENSION`, or a byte count that overflows or
/// exceeds `MAX_THUMBNAIL_DECODE_BYTES`.
#[cfg(windows)]
fn dib_buffer_len(w: i32, h: i32) -> Option<usize> {
    if w <= 0 || h <= 0 {
        return None;
    }
    let (w, h) = (w as u32, h as u32);
    if w > MAX_THUMBNAIL_DECODE_DIMENSION || h > MAX_THUMBNAIL_DECODE_DIMENSION {
        return None;
    }
    let len = (w as usize).checked_mul(h as usize)?.checked_mul(4)?;
    if len as u64 > MAX_THUMBNAIL_DECODE_BYTES {
        return None;
    }
    Some(len)
}

/// Windows-native fallback: ask the Shell thumbnail provider for a bitmap and
/// re-encode it to JPEG. `IShellItemImageFactory` delegates to whatever thumbnail
/// handler is registered for the file type, so this covers video (Media
/// Foundation) and HEIC (with the HEIF Image Extensions installed) — the same
/// thumbnails Explorer shows — without bundling any codec.
#[cfg(windows)]
fn generate_with_shell(src: &Path, max: u32, out: &Path) -> bool {
    use std::ffi::c_void;
    use windows::core::{HSTRING, PCWSTR};
    use windows::Win32::Foundation::SIZE;
    use windows::Win32::Graphics::Gdi::{
        DeleteObject, GetDC, GetDIBits, GetObjectW, ReleaseDC, BITMAP, BITMAPINFO,
        BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, HGDIOBJ,
    };
    use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED};
    use windows::Win32::UI::Shell::{
        IShellItemImageFactory, SHCreateItemFromParsingName, SIIGBF_THUMBNAILONLY,
    };

    unsafe {
        // COM must be live on this thread; balance only when we actually init it
        // (S_FALSE = already init here still adds a ref; RPC_E_CHANGED_MODE does not).
        let init = CoInitializeEx(None, COINIT_MULTITHREADED);
        let need_uninit = init.is_ok();

        let render = || -> windows::core::Result<bool> {
            let wide = HSTRING::from(src.as_os_str().to_string_lossy().as_ref());
            let factory: IShellItemImageFactory =
                SHCreateItemFromParsingName(PCWSTR(wide.as_ptr()), None)?;
            // THUMBNAILONLY: never accept a generic file-type icon as a "thumbnail".
            let hbitmap = factory.GetImage(
                SIZE {
                    cx: max as i32,
                    cy: max as i32,
                },
                SIIGBF_THUMBNAILONLY,
            )?;

            let mut info = BITMAP::default();
            let got = GetObjectW(
                HGDIOBJ(hbitmap.0),
                std::mem::size_of::<BITMAP>() as i32,
                Some(&mut info as *mut _ as *mut c_void),
            );
            if got == 0 {
                let _ = DeleteObject(HGDIOBJ(hbitmap.0));
                return Ok(false);
            }
            let (w, h) = (info.bmWidth, info.bmHeight);
            // A misbehaving handler that ignores `SIZE` must not blow the
            // allocation below open; bail before touching the bitmap further.
            let Some(buf_len) = dib_buffer_len(w, h) else {
                let _ = DeleteObject(HGDIOBJ(hbitmap.0));
                return Ok(false);
            };

            // Pull the pixels as a 32-bit top-down DIB (negative height).
            let mut bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: w,
                    biHeight: -h,
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut buf = vec![0u8; buf_len];
            let hdc = GetDC(None);
            let scanned = GetDIBits(
                hdc,
                hbitmap,
                0,
                h as u32,
                Some(buf.as_mut_ptr() as *mut c_void),
                &mut bmi,
                DIB_RGB_COLORS,
            );
            ReleaseDC(None, hdc);
            let _ = DeleteObject(HGDIOBJ(hbitmap.0));
            if scanned == 0 {
                return Ok(false);
            }

            // GDI hands back BGRA rows; flatten to RGB (thumbnails are opaque).
            let mut rgb = image::RgbImage::new(w as u32, h as u32);
            for y in 0..h as u32 {
                for x in 0..w as u32 {
                    let i = ((y * w as u32 + x) * 4) as usize;
                    rgb.put_pixel(x, y, image::Rgb([buf[i + 2], buf[i + 1], buf[i]]));
                }
            }
            let thumb = fit_preview(image::DynamicImage::ImageRgb8(rgb), max);

            // Encode to a process-unique temp sibling and rename onto `out` only
            // on success, so a concurrent reader of `out` never observes a
            // partially-encoded JPEG (dc066bc5).
            let Some(tmp) = temporary_output_path(out, "shell") else {
                return Ok(false);
            };
            let published = thumb
                .save_with_format(&tmp, image::ImageFormat::Jpeg)
                .is_ok()
                && promote_temporary_output(&tmp, out);
            if !published {
                let _ = fs::remove_file(&tmp);
            }
            Ok(published)
        };

        let result = render().unwrap_or(false);
        if need_uninit {
            CoUninitialize();
        }
        result
    }
}

#[cfg(target_os = "macos")]
const EXTERNAL_THUMBNAILER_TIMEOUT: Duration = Duration::from_secs(30);

/// Wait for an OS thumbnailing tool without allowing it to monopolize a worker
/// forever. `wait` after `kill` reaps the child on every timeout/error path.
#[cfg(target_os = "macos")]
fn command_succeeds_within_timeout(command: &mut Command) -> bool {
    let Ok(mut child) = command.spawn() else {
        return false;
    };
    let deadline = Instant::now() + EXTERNAL_THUMBNAILER_TIMEOUT;

    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status.success(),
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(50));
            }
            Ok(None) | Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return false;
            }
        }
    }
}
/// Build a unique sibling path so an incomplete render is never observable at
/// the cache path. Used by every backend now (dc066bc5): two concurrent
/// preview workers that miss the same cache key must never race to encode
/// into `out` directly, or one can observe the other's half-written file.
fn temporary_output_path(out: &Path, kind: &str) -> Option<PathBuf> {
    Some(out.parent()?.join(format!(
        ".{}-{kind}-{}",
        out.file_name()?.to_string_lossy(),
        uuid::Uuid::new_v4()
    )))
}

/// Promote a completed temporary render without exposing a partial cache file.
///
/// The copy fallback also uses a sibling temporary path so a failed copy cannot
/// poison `out`; neither failure path removes an existing cache entry.
fn promote_temporary_output(tmp: &Path, out: &Path) -> bool {
    match fs::rename(tmp, out) {
        Ok(()) => out.is_file(),
        Err(_) => {
            let Some(copy_tmp) = temporary_output_path(out, "copy") else {
                return false;
            };
            let copied = fs::copy(tmp, &copy_tmp).is_ok() && copy_tmp.is_file();
            let promoted = copied && fs::rename(&copy_tmp, out).is_ok();
            let _ = fs::remove_file(&copy_tmp);
            if promoted {
                let _ = fs::remove_file(tmp);
            }
            promoted && out.is_file()
        }
    }
}

/// Removes a Quick Look scratch directory even when its process times out or an
/// early error returns from `generate_qlmanage`.
#[cfg(target_os = "macos")]
struct TempDirGuard(PathBuf);

#[cfg(target_os = "macos")]
impl TempDirGuard {
    fn create(path: PathBuf) -> std::io::Result<Self> {
        fs::create_dir(&path)?;
        Ok(Self(path))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

#[cfg(target_os = "macos")]
impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[cfg(target_os = "macos")]
fn generate_sips(src: &Path, max: u32, out: &Path) -> bool {
    let Some(tmp) = temporary_output_path(out, "sips") else {
        return false;
    };
    let max = image::image_dimensions(src)
        .map(|(width, height)| max.min(width.max(height)))
        .unwrap_or(max);
    let mut command = Command::new("/usr/bin/sips");
    command
        .arg("-Z")
        .arg(max.to_string())
        .args(["-s", "format", "jpeg"])
        .arg(src)
        .arg("--out")
        .arg(&tmp);
    let succeeded = command_succeeds_within_timeout(&mut command)
        && tmp.is_file()
        && promote_temporary_output(&tmp, out);
    if !succeeded {
        let _ = fs::remove_file(&tmp);
    }
    succeeded
}

#[cfg(target_os = "macos")]
fn generate_qlmanage(src: &Path, max: u32, out: &Path) -> bool {
    // qlmanage writes "<input name>.png" into an output directory; render into a
    // private temp dir, then move the single produced file to the cache path.
    let tmp_path = match out.parent().and_then(|p| {
        out.file_stem().map(|s| {
            p.join(format!(
                ".ql-{}-{}",
                s.to_string_lossy(),
                uuid::Uuid::new_v4()
            ))
        })
    }) {
        Some(d) => d,
        None => return false,
    };
    let tmp = match TempDirGuard::create(tmp_path) {
        Ok(dir) => dir,
        Err(_) => return false,
    };

    let mut command = Command::new("/usr/bin/qlmanage");
    command
        .args(["-t", "-s"])
        .arg(max.to_string())
        .arg("-o")
        .arg(tmp.path())
        .arg(src);
    let ran = command_succeeds_within_timeout(&mut command);

    let produced = if ran {
        fs::read_dir(tmp.path()).ok().and_then(|rd| {
            rd.filter_map(|e| e.ok())
                .map(|e| e.path())
                .find(|p| p.extension().map(|x| x == "png").unwrap_or(false))
        })
    } else {
        None
    };

    let moved = match produced {
        Some(p) => promote_temporary_output(&p, out),
        None => false,
    };

    moved && out.is_file()
}

/// The image crate must decode the source before it can resize. These limits
/// bound each of the eight concurrent preview workers to a practical amount of
/// memory while still admitting ordinary camera-sized images.
const MAX_THUMBNAIL_DECODE_DIMENSION: u32 = 8_192;
const MAX_THUMBNAIL_DECODE_BYTES: u64 = 64 * 1024 * 1024;

fn thumbnail_decode_limits() -> image::Limits {
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_THUMBNAIL_DECODE_DIMENSION);
    limits.max_image_height = Some(MAX_THUMBNAIL_DECODE_DIMENSION);
    limits.max_alloc = Some(MAX_THUMBNAIL_DECODE_BYTES);
    limits
}

fn fit_preview(image: image::DynamicImage, max: u32) -> image::DynamicImage {
    if image.width() <= max && image.height() <= max {
        image
    } else {
        image.thumbnail(max, max)
    }
}

fn generate_with_image(src: &Path, max: u32, out: &Path) -> bool {
    let mut reader = match image::ImageReader::open(src) {
        Ok(reader) => reader,
        Err(_) => return false,
    };
    // `decode` checks the dimensions/allocation limits before reading pixels.
    reader.limits(thumbnail_decode_limits());
    let decoded = match reader.decode() {
        Ok(img) => img,
        Err(_) => return false,
    };
    let oriented = apply_orientation(src, decoded);
    let thumb = fit_preview(oriented, max);
    // JPEG has no alpha channel; flatten to RGB before encoding.
    let rgb = image::DynamicImage::ImageRgb8(thumb.into_rgb8());

    // Encode into a process-unique temp sibling and rename onto `out` only on
    // success, so a concurrent cache-miss on the same key never reads a
    // half-written JPEG (dc066bc5).
    let Some(tmp) = temporary_output_path(out, "image") else {
        return false;
    };
    let published = rgb.save_with_format(&tmp, image::ImageFormat::Jpeg).is_ok()
        && promote_temporary_output(&tmp, out);
    if !published {
        let _ = fs::remove_file(&tmp);
    }
    published
}

/// Scan `src` for embedded JPEG headers using a small rolling buffer, so we
/// never hold the whole (often 20-100MB) RAW file in memory. Only a bounded
/// number of plausible headers are retained; a malformed RAW cannot grow this
/// vector or force unlimited header probes.
const MAX_RAW_JPEG_CANDIDATES: usize = 16;

fn is_jpeg_header_marker(marker: u8) -> bool {
    matches!(
        marker,
        0xC0..=0xC3
            | 0xC5..=0xC7
            | 0xC9..=0xCB
            | 0xCD..=0xCF
            | 0xDB
            | 0xDD
            | 0xE0..=0xEF
            | 0xFE
    )
}

fn find_embedded_jpeg_offsets(src: &Path) -> Vec<u64> {
    let mut file = match fs::File::open(src) {
        Ok(f) => f,
        Err(_) => return Vec::new(),
    };
    const CHUNK: usize = 1 << 16; // 64 KiB
    let mut buf = vec![0u8; CHUNK + 3]; // retained bytes cover a split JPEG header
    let mut offsets = Vec::with_capacity(MAX_RAW_JPEG_CANDIDATES);
    let mut base: u64 = 0; // absolute offset of buf[0]
    let mut carry = 0usize; // bytes retained from the previous chunk at buf[0..carry]
    loop {
        let n = match file.read(&mut buf[carry..]) {
            Ok(0) => break,
            Ok(n) => n,
            Err(_) => break,
        };
        let filled = carry + n;
        let mut i = 0usize;
        while i + 4 <= filled {
            if buf[i] == 0xFF
                && buf[i + 1] == 0xD8
                && buf[i + 2] == 0xFF
                && is_jpeg_header_marker(buf[i + 3])
            {
                offsets.push(base + i as u64);
                if offsets.len() == MAX_RAW_JPEG_CANDIDATES {
                    return offsets;
                }
            }
            i += 1;
        }
        // Retain the last 3 bytes so an SOI plus following marker split across
        // the chunk boundary is still validated on the next pass.
        let keep = filled.min(3);
        let drop = filled - keep;
        buf.copy_within(drop..filled, 0);
        base += drop as u64;
        carry = keep;
    }
    offsets
}

/// Read up to `len` bytes from `src` starting at `offset`, capping the request so
/// a corrupt length can't blow up memory. Real camera previews are a few MB.
const MAX_RAW_PREVIEW_BYTES: usize = 32 * 1024 * 1024;

fn read_file_range(src: &Path, offset: u64, len: usize) -> Option<Vec<u8>> {
    let len = len.min(MAX_RAW_PREVIEW_BYTES);
    let mut file = fs::File::open(src).ok()?;
    file.seek(SeekFrom::Start(offset)).ok()?;
    let mut buf = vec![0u8; len];
    let mut read = 0usize;
    while read < len {
        match file.read(&mut buf[read..]) {
            Ok(0) => break,
            Ok(n) => read += n,
            Err(_) => return None,
        }
    }
    buf.truncate(read);
    Some(buf)
}

fn jpeg_dimensions(header: &[u8]) -> Option<(u32, u32)> {
    let mut reader = image::ImageReader::with_format(Cursor::new(header), image::ImageFormat::Jpeg);
    reader.limits(thumbnail_decode_limits());
    reader.into_dimensions().ok()
}

fn decode_jpeg_preview(bytes: &[u8]) -> Option<image::DynamicImage> {
    let mut reader = image::ImageReader::with_format(Cursor::new(bytes), image::ImageFormat::Jpeg);
    reader.limits(thumbnail_decode_limits());
    reader.decode().ok()
}

/// Decode the largest eligible embedded JPEG preview from a camera RAW file and
/// write a JPEG thumbnail. Pure Rust (no RAW decoder); works on every platform.
/// Memory is bounded to a small header probe per bounded candidate plus one
/// preview read at a time — never the whole RAW file.
fn generate_with_raw_preview(src: &Path, max: u32, out: &Path) -> bool {
    let offsets = find_embedded_jpeg_offsets(src);
    if offsets.is_empty() {
        return false;
    }
    let file_len = fs::metadata(src).map(|m| m.len()).unwrap_or(0);

    // The JPEG SOF marker sits near the start, so rank bounded candidates without
    // reading any full stream. If the largest later fails to decode, fall back to
    // the next preview instead of discarding a usable camera thumbnail.
    const PROBE_BYTES: usize = 256 * 1024;
    let mut candidates = Vec::with_capacity(offsets.len());
    for &off in &offsets {
        let header = match read_file_range(src, off, PROBE_BYTES) {
            Some(bytes) if !bytes.is_empty() => bytes,
            _ => continue,
        };
        if let Some((w, h)) = jpeg_dimensions(&header) {
            candidates.push((u64::from(w) * u64::from(h), off));
        }
    }
    candidates.sort_unstable_by(|(left, _), (right, _)| right.cmp(left));

    // Encode each attempt into a process-unique temp sibling and only rename
    // onto `out` on success, so a concurrent cache-miss on the same key never
    // reads a half-written JPEG, and a failed attempt never disturbs an
    // existing cache entry (dc066bc5).
    let Some(tmp) = temporary_output_path(out, "raw") else {
        return false;
    };
    for (_, off) in candidates {
        // Read the chosen stream up to the next embedded marker (or EOF).
        // Trailing raw sensor bytes are harmless: the JPEG decoder stops at EOI.
        let end = offsets
            .iter()
            .copied()
            .find(|&other| other > off)
            .unwrap_or(file_len);
        let span = end
            .saturating_sub(off)
            .max(1)
            .min(MAX_RAW_PREVIEW_BYTES as u64) as usize;
        let bytes = match read_file_range(src, off, span) {
            Some(bytes) => bytes,
            None => continue,
        };
        let Some(decoded) = decode_jpeg_preview(&bytes) else {
            continue;
        };
        // The embedded preview inherits the sensor's readout orientation, so
        // rotate it the same way the full-decode path does; without this a
        // portrait RAW previews sideways.
        let thumb = fit_preview(apply_orientation(src, decoded), max);
        // JPEG has no alpha channel; flatten to RGB before encoding.
        let rgb = image::DynamicImage::ImageRgb8(thumb.into_rgb8());
        if rgb.save_with_format(&tmp, image::ImageFormat::Jpeg).is_ok()
            && promote_temporary_output(&tmp, out)
        {
            return true;
        }
        let _ = fs::remove_file(&tmp);
    }
    false
}

fn read_orientation(src: &Path) -> Option<u32> {
    let file = fs::File::open(src).ok()?;
    let mut reader = std::io::BufReader::new(file);
    let exif = exif::Reader::new().read_from_container(&mut reader).ok()?;
    let field = exif.get_field(exif::Tag::Orientation, exif::In::PRIMARY)?;
    field.value.get_uint(0)
}

fn apply_orientation(src: &Path, img: image::DynamicImage) -> image::DynamicImage {
    match read_orientation(src).unwrap_or(1) {
        2 => img.fliph(),
        3 => img.rotate180(),
        4 => img.flipv(),
        5 => img.rotate90().fliph(),
        6 => img.rotate90(),
        7 => img.rotate270().fliph(),
        8 => img.rotate270(),
        _ => img,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    /// `thumbnail` reads and writes the one real cache directory and prunes it on
    /// every write, so two tests exercising it in parallel can evict each other's
    /// just-published entry. Serialize the tests that go through the full cache
    /// path, recovering from poisoning so one failure does not cascade.
    static CACHE_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn renders_png_via_image_backend() {
        // A repo PNG icon exercises the portable `image` path on every platform.
        let src = concat!(env!("CARGO_MANIFEST_DIR"), "/icons/128x128.png");
        let out = std::env::temp_dir().join("immich_shuttle_thumb_test.jpg");
        let _ = fs::remove_file(&out);
        assert!(generate_with_image(Path::new(src), 64, &out));
        let (w, h) = image::image_dimensions(&out).unwrap();
        assert!(w <= 64 && h <= 64 && w > 0 && h > 0);
        let _ = fs::remove_file(&out);
    }

    #[test]
    fn inspection_preview_keeps_framing_and_rejects_oversized_outputs() {
        let dir = std::env::temp_dir().join(format!("inspection-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let src = dir.join("source.png");
        let out = dir.join("preview.jpg");
        image::RgbImage::new(900, 600).save(&src).unwrap();
        assert!(generate_with_image(&src, MAX_PREVIEW_PX, &out));
        let result = to_result("source", &out).unwrap();
        assert_eq!((result.width, result.height), (900, 600));
        let data = result.data_url.unwrap();
        let decoded = STANDARD.decode(data.split_once(',').unwrap().1).unwrap();
        let image = image::load_from_memory(&decoded).unwrap();
        assert_eq!((image.width(), image.height()), (900, 600));
        let oversized = dir.join("oversized.png");
        image::RgbImage::new(MAX_PREVIEW_PX + 1, 1)
            .save(&oversized)
            .unwrap();
        assert_eq!(
            to_result("source", &oversized).unwrap_err(),
            "preview_output_dimensions_exceed_limit"
        );
        let oversized_bytes = dir.join("oversized.jpg");
        fs::File::create(&oversized_bytes)
            .unwrap()
            .set_len(MAX_PREVIEW_OUTPUT_BYTES + 1)
            .unwrap();
        assert_eq!(
            to_result("source", &oversized_bytes).unwrap_err(),
            "preview_output_too_large"
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn image_backend_rejects_source_over_decode_dimension_limit() {
        let src =
            std::env::temp_dir().join(format!("immich_shuttle_oversize_{}.png", Uuid::new_v4()));
        let out =
            std::env::temp_dir().join(format!("immich_shuttle_oversize_{}.jpg", Uuid::new_v4()));
        image::RgbImage::new(MAX_THUMBNAIL_DECODE_DIMENSION + 1, 1)
            .save(&src)
            .unwrap();

        assert!(!generate_with_image(&src, 64, &out));
        assert!(!out.exists());

        let _ = fs::remove_file(&src);
    }

    #[test]
    fn missing_file_is_placeholder() {
        let _guard = CACHE_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let r = thumbnail_with_outcome("/no/such/file.jpg", 64).0;
        assert!(r.data_url.is_none());
        assert_eq!(r.width, 0);
    }

    #[test]
    fn video_extension_detected() {
        assert!(is_video_ext("mov"));
        assert!(!is_video_ext("jpg"));
    }

    #[test]
    fn thumbnail_produces_data_url_for_png() {
        // Full path: macOS uses sips, other platforms use the image backend.
        let _guard = CACHE_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let src = concat!(env!("CARGO_MANIFEST_DIR"), "/icons/128x128.png");
        let r = thumbnail_with_outcome(src, 64).0;
        assert!(r.data_url.is_some(), "expected a thumbnail data url");
        assert!(r.width > 0 && r.height > 0);
        assert!(r.data_url.unwrap().starts_with("data:image/"));
    }

    fn jpeg_of(w: u32, h: u32) -> Vec<u8> {
        jpeg_of_color(w, h, [20, 40, 80])
    }

    fn jpeg_of_color(w: u32, h: u32, rgb: [u8; 3]) -> Vec<u8> {
        let img = image::RgbImage::from_pixel(w, h, image::Rgb(rgb));
        let mut buf = Cursor::new(Vec::new());
        image::DynamicImage::ImageRgb8(img)
            .write_to(&mut buf, image::ImageFormat::Jpeg)
            .unwrap();
        buf.into_inner()
    }

    /// Grow a JPEG to exactly `len` bytes by inserting a comment (COM) segment
    /// after the SOI marker. Every decoder skips COM, so both variants stay
    /// renderable by whichever backend the platform uses — unlike padding after
    /// EOI, which some decoders reject.
    fn jpeg_padded_to(data: &[u8], len: usize) -> Vec<u8> {
        let extra = len - data.len();
        if extra == 0 {
            return data.to_vec();
        }
        assert!(
            (4..=65_537).contains(&extra),
            "padding {extra} does not fit one COM segment"
        );
        let payload = extra - 4;
        let mut out = Vec::with_capacity(len);
        out.extend_from_slice(&data[..2]);
        out.extend_from_slice(&[0xFF, 0xFE]);
        out.extend_from_slice(&((payload as u16) + 2).to_be_bytes());
        // SOI (2) + marker (2) + length field (2) are already in `out`.
        out.resize(6 + payload, b' ');
        out.extend_from_slice(&data[2..]);
        assert_eq!(out.len(), len);
        out
    }

    #[test]
    fn raw_extension_detected() {
        assert!(is_raw_ext("cr3"));
        assert!(is_raw_ext("dng"));
        assert!(!is_raw_ext("jpg"));
        assert!(!is_raw_ext("mov"));
    }

    #[test]
    fn finds_all_embedded_jpeg_offsets() {
        // junk, small thumbnail JPEG, junk, full-size preview JPEG, trailing bytes.
        let small = jpeg_of(16, 16);
        let big = jpeg_of(200, 120);
        let mut data = vec![0x00, 0x11, 0x22, 0x33];
        let small_off = data.len() as u64;
        data.extend_from_slice(&small);
        data.extend_from_slice(&[0xDE, 0xAD, 0xBE, 0xEF]);
        let big_off = data.len() as u64;
        data.extend_from_slice(&big);
        data.extend_from_slice(&[0x99, 0x88]);

        let src =
            std::env::temp_dir().join(format!("immich_shuttle_offsets_{}.cr2", Uuid::new_v4()));
        fs::write(&src, &data).unwrap();
        let offsets = find_embedded_jpeg_offsets(&src);
        let _ = fs::remove_file(&src);
        assert!(
            offsets.contains(&small_off),
            "should find the thumbnail SOI"
        );
        assert!(offsets.contains(&big_off), "should find the preview SOI");
    }

    #[test]
    fn raw_jpeg_candidate_scan_validates_and_caps_headers() {
        let mut data = vec![0xFF, 0xD8, 0xFF, 0x00]; // not a valid JPEG header marker
        for _ in 0..(MAX_RAW_JPEG_CANDIDATES + 4) {
            data.extend_from_slice(&[0xFF, 0xD8, 0xFF, 0xE0]);
        }
        let src = std::env::temp_dir().join(format!(
            "immich_shuttle_candidate_limit_{}.cr2",
            Uuid::new_v4()
        ));
        fs::write(&src, data).unwrap();

        let offsets = find_embedded_jpeg_offsets(&src);

        let _ = fs::remove_file(&src);
        assert_eq!(offsets.len(), MAX_RAW_JPEG_CANDIDATES);
        assert!(!offsets.contains(&0));
    }

    #[test]
    fn generate_picks_largest_preview() {
        // The 200x120 preview must be chosen over the 16x16 thumbnail; the written
        // thumbnail preserves the preview's landscape aspect (a thumbnail would be
        // square), proving the picker read the larger stream.
        let small = jpeg_of(16, 16);
        let big = jpeg_of(200, 120);
        let mut data = vec![0x00, 0x11, 0x22, 0x33];
        data.extend_from_slice(&small);
        data.extend_from_slice(&[0xDE, 0xAD, 0xBE, 0xEF]);
        data.extend_from_slice(&big);
        let src = std::env::temp_dir().join(format!("immich_shuttle_pick_{}.cr2", Uuid::new_v4()));
        let out = std::env::temp_dir().join(format!("immich_shuttle_pick_{}.jpg", Uuid::new_v4()));
        fs::write(&src, &data).unwrap();
        let _ = fs::remove_file(&out);
        assert!(generate_with_raw_preview(&src, 64, &out));
        let (w, h) = image::image_dimensions(&out).unwrap();
        assert!(
            w > h,
            "aspect should match the 200x120 preview, got {w}x{h}"
        );
        let _ = fs::remove_file(&src);
        let _ = fs::remove_file(&out);
    }

    #[test]
    fn finds_marker_across_chunk_boundary() {
        // Place the SOI at byte 65536 so it straddles the 64 KiB read window and
        // is only matched via the carried bytes on the next pass.
        let big = jpeg_of(80, 60);
        let mut data = vec![0u8; 65536];
        let off = data.len() as u64;
        data.extend_from_slice(&big);
        let src =
            std::env::temp_dir().join(format!("immich_shuttle_boundary_{}.cr2", Uuid::new_v4()));
        fs::write(&src, &data).unwrap();
        let offsets = find_embedded_jpeg_offsets(&src);
        let _ = fs::remove_file(&src);
        assert!(
            offsets.contains(&off),
            "SOI straddling the chunk boundary must be found; got {offsets:?}"
        );
    }

    #[test]
    fn raw_preview_backend_writes_thumbnail() {
        let big = jpeg_of(300, 200);
        let mut data = vec![0x49, 0x49, 0x2A, 0x00]; // TIFF-ish header bytes
        data.extend_from_slice(&big);
        let src = std::env::temp_dir().join("immich_shuttle_raw_test.cr2");
        let out = std::env::temp_dir().join("immich_shuttle_raw_test_thumb.jpg");
        fs::write(&src, &data).unwrap();
        let _ = fs::remove_file(&out);
        assert!(generate_with_raw_preview(&src, 64, &out));
        let (w, h) = image::image_dimensions(&out).unwrap();
        assert!(w <= 64 && h <= 64 && w > 0 && h > 0);
        let _ = fs::remove_file(&src);
        let _ = fs::remove_file(&out);
    }

    #[test]
    fn no_embedded_jpeg_returns_false() {
        let src = std::env::temp_dir().join("immich_shuttle_raw_none.cr2");
        let out = std::env::temp_dir().join("immich_shuttle_raw_none_thumb.jpg");
        fs::write(&src, [0u8; 256]).unwrap();
        let _ = fs::remove_file(&out);
        assert!(!generate_with_raw_preview(&src, 64, &out));
        let _ = fs::remove_file(&src);
    }

    #[test]
    fn prune_dir_evicts_oldest_until_under_budget() {
        let dir = std::env::temp_dir().join(format!("immich_shuttle_prune_{}", Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();

        // Five 1 KiB files whose modification times are pinned explicitly,
        // oldest first. Eviction order is exactly what this test asserts, and
        // the production sweep orders by mtime, so the fixture ordering must
        // not depend on write speed or on the filesystem's timestamp
        // resolution: two equal mtimes would leave the unspecified `read_dir`
        // order deciding which files survive.
        let mut paths = Vec::new();
        for i in 0..5u64 {
            let p = dir.join(format!("t{i}.jpg"));
            fs::write(&p, vec![0u8; 1024]).unwrap();
            fs::File::open(&p)
                .unwrap()
                .set_modified(UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000 + i * 60))
                .unwrap();
            paths.push(p);
        }

        // Budget of 2.5 KiB must leave the two newest (t3, t4) and drop t0..t2.
        prune_dir_to_size(&dir, 2560);

        assert!(!paths[0].exists() && !paths[1].exists() && !paths[2].exists());
        assert!(paths[3].exists() && paths[4].exists());

        let total: u64 = fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter_map(|e| e.metadata().ok())
            .map(|m| m.len())
            .sum();
        assert!(total <= 2560);

        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn stale_quick_look_scratch_dirs_are_removed_without_touching_other_entries() {
        let dir = std::env::temp_dir().join(format!("immich_shuttle_ql_prune_{}", Uuid::new_v4()));
        let scratch = dir.join(".ql-abandoned");
        let unrelated = dir.join(".cache-kept");
        fs::create_dir_all(&scratch).unwrap();
        fs::create_dir(&unrelated).unwrap();

        prune_ql_scratch_dirs_older_than(&dir, std::time::Duration::ZERO);

        assert!(!scratch.exists());
        assert!(unrelated.exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn failed_temporary_promotion_preserves_existing_cache_file() {
        let dir = std::env::temp_dir().join(format!("immich_shuttle_promote_{}", Uuid::new_v4()));
        fs::create_dir(&dir).unwrap();
        let out = dir.join("thumb.jpg");
        let missing_tmp = dir.join("missing.tmp");
        fs::write(&out, b"completed by another renderer").unwrap();

        assert!(!promote_temporary_output(&missing_tmp, &out));
        assert_eq!(fs::read(&out).unwrap(), b"completed by another renderer");

        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(windows)]
    #[test]
    fn dib_buffer_len_bounds_allocation() {
        assert_eq!(dib_buffer_len(256, 256), Some(256 * 256 * 4));
        assert_eq!(dib_buffer_len(0, 10), None);
        assert_eq!(dib_buffer_len(100_000, 100_000), None);
        assert_eq!(dib_buffer_len(i32::MAX, i32::MAX), None);
    }

    #[test]
    fn cache_key_changes_when_only_size_changes() {
        // A file replaced in place while keeping its mtime (restore from
        // backup, `cp -p`, coarse filesystem timestamp resolution) must miss
        // the previous file's cache entry, so size has to be part of the key.
        // The mtime is pinned to the same instant for both writes so real
        // nanosecond mtime resolution can't accidentally mask the bug this
        // guards against (the key would also change if mtime moved).
        let path = std::env::temp_dir().join(format!("immich_shuttle_key_{}", Uuid::new_v4()));
        let fixed_mtime = std::time::SystemTime::now();

        fs::write(&path, vec![0u8; 16]).unwrap();
        fs::File::open(&path)
            .unwrap()
            .set_modified(fixed_mtime)
            .unwrap();
        let key_small = cache_key(&path, 64).unwrap();

        fs::write(&path, vec![0u8; 32]).unwrap();
        fs::File::open(&path)
            .unwrap()
            .set_modified(fixed_mtime)
            .unwrap();
        let key_big = cache_key(&path, 64).unwrap();

        let _ = fs::remove_file(&path);
        assert_ne!(
            key_small, key_big,
            "cache_key must change when only file size changes"
        );
    }

    #[test]
    fn same_length_rewrite_with_restored_mtime_is_not_served_from_cache() {
        // The grid the user picks uploads from must never show the previous
        // photo. `cp -p`, a restore tool, or a coarse-mtime removable
        // filesystem can leave path, length and mtime all unchanged while the
        // bytes are different, so the key has to commit to the bytes too.
        let _guard = CACHE_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let src = std::env::temp_dir().join(format!("immich_shuttle_swap_{}.jpg", Uuid::new_v4()));
        let blue = jpeg_of_color(48, 48, [10, 20, 200]);
        let amber = jpeg_of_color(48, 48, [240, 190, 30]);
        let len = blue.len().max(amber.len()) + 64;

        fs::write(&src, jpeg_padded_to(&blue, len)).unwrap();
        // Pin the mtime so the two writes are indistinguishable by mtime, size
        // and path -- exactly the case the old key could not tell apart.
        let fixed_mtime = std::time::SystemTime::now();
        fs::File::open(&src)
            .unwrap()
            .set_modified(fixed_mtime)
            .unwrap();
        let key_before = cache_key(&src, 64).unwrap();
        let (first, first_outcome, _) = thumbnail_with_source(src.to_str().unwrap(), 64);
        assert_eq!(first_outcome, ThumbnailOutcome::Ok);

        fs::write(&src, jpeg_padded_to(&amber, len)).unwrap();
        fs::File::open(&src)
            .unwrap()
            .set_modified(fixed_mtime)
            .unwrap();
        assert_eq!(
            fs::metadata(&src).unwrap().len(),
            len as u64,
            "the replacement must keep the original byte length"
        );
        let key_after = cache_key(&src, 64).unwrap();
        let (second, second_outcome, second_source) =
            thumbnail_with_source(src.to_str().unwrap(), 64);

        let cache = cache_dir().unwrap();
        let _ = fs::remove_file(&src);
        for key in [&key_before, &key_after] {
            let _ = fs::remove_file(cache.join(format!("{key}.jpg")));
            let _ = fs::remove_file(cache.join(format!("{key}.png")));
        }
        assert_eq!(second_outcome, ThumbnailOutcome::Ok);
        assert_eq!(
            second_source,
            ThumbnailSource::Rendered,
            "a same-length, same-mtime rewrite must miss the cache"
        );
        assert_ne!(
            first.data_url, second.data_url,
            "the second tile must show the new bytes, not the cached photo"
        );
    }

    #[test]
    fn untouched_file_is_served_from_cache_on_the_second_request() {
        // The strengthened key must still hit for an unchanged file: the grid
        // renders hundreds of tiles and cannot re-decode every one on re-scan.
        let _guard = CACHE_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let src = std::env::temp_dir().join(format!("immich_shuttle_hit_{}.jpg", Uuid::new_v4()));
        fs::write(&src, jpeg_of(48, 48)).unwrap();

        let (first, first_outcome, first_source) = thumbnail_with_source(src.to_str().unwrap(), 64);
        let (second, second_outcome, second_source) =
            thumbnail_with_source(src.to_str().unwrap(), 64);

        let key = cache_key(&src, 64).unwrap();
        let cache = cache_dir().unwrap();
        let _ = fs::remove_file(&src);
        let _ = fs::remove_file(cache.join(format!("{key}.jpg")));
        let _ = fs::remove_file(cache.join(format!("{key}.png")));

        assert_eq!(first_outcome, ThumbnailOutcome::Ok);
        assert_eq!(second_outcome, ThumbnailOutcome::Ok);
        assert_eq!(first_source, ThumbnailSource::Rendered);
        assert_eq!(
            second_source,
            ThumbnailSource::Cache,
            "an untouched file must hit the cache on the second request"
        );
        assert_eq!(first.data_url, second.data_url);
    }

    #[test]
    fn unsupported_extension_reports_unsupported() {
        let _guard = CACHE_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let src =
            std::env::temp_dir().join(format!("immich_shuttle_unsupported_{}.xyz", Uuid::new_v4()));
        fs::write(&src, b"not a supported media format").unwrap();

        let (_, outcome) = thumbnail_with_outcome(src.to_str().unwrap(), MAX_PX);

        assert_eq!(outcome, ThumbnailOutcome::Unsupported);
        let _ = fs::remove_file(&src);
    }

    #[test]
    fn corrupt_cache_entry_reports_hard_failure_reason() {
        let _guard = CACHE_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let src = std::env::temp_dir().join(format!(
            "immich_shuttle_corrupt_cache_{}.jpg",
            Uuid::new_v4()
        ));
        fs::write(&src, jpeg_of(32, 32)).unwrap();

        let cache = cache_dir().unwrap();
        let key = cache_key(&src, MAX_PX).unwrap();
        let jpg = cache.join(format!("{key}.jpg"));
        fs::write(&jpg, b"not a real jpeg").unwrap();

        let (_, outcome) = thumbnail_with_outcome(src.to_str().unwrap(), MAX_PX);

        match outcome {
            ThumbnailOutcome::Failed(reason) => {
                assert!(reason.contains("cache_entry_decode"));
            }
            other => panic!("expected cache decode failure, got {other:?}"),
        }
        assert!(!jpg.exists());
        let _ = fs::remove_file(&src);
    }

    #[test]
    fn truncated_cache_entry_self_heals() {
        // Seed a cache entry that can't be decoded (crash mid-write, or a
        // pre-atomic-publish leftover from before dc066bc5). `thumbnail` must
        // never serve it as a permanent "hit": the request that finds it
        // returns a placeholder and deletes the bad file, so the *next*
        // request finds the slot free and regenerates a real thumbnail.
        let _guard = CACHE_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let src =
            std::env::temp_dir().join(format!("immich_shuttle_heal_src_{}.jpg", Uuid::new_v4()));
        fs::write(&src, jpeg_of(32, 32)).unwrap();

        let cache = cache_dir().unwrap();
        let key = cache_key(&src, MAX_PX).unwrap();
        let jpg = cache.join(format!("{key}.jpg"));
        fs::write(&jpg, b"not a real jpeg").unwrap();

        let first = thumbnail_with_outcome(src.to_str().unwrap(), MAX_PX).0;
        assert!(
            first.data_url.is_none(),
            "an undecodable cache entry must never be served as a hit"
        );
        assert!(
            !jpg.exists(),
            "the corrupt cache entry must be deleted, not left to poison later requests"
        );

        let second = thumbnail_with_outcome(src.to_str().unwrap(), MAX_PX).0;
        assert!(
            second.data_url.is_some(),
            "the freed cache slot should regenerate a real thumbnail"
        );
        assert!(second.width > 0 && second.height > 0);

        let _ = fs::remove_file(&src);
        let _ = fs::remove_file(&jpg);
    }

    #[test]
    fn supported_formats_cover_portable_raw_and_platform_extensions() {
        // Supported image files render as grid tiles, while unsupported files and platform
        // limits stay explicit.
        for ext in ["jpg", "jpeg", "png", "tif", "tiff", "webp", "gif", "bmp"] {
            assert!(is_supported_format(ext), "portable extension {ext}");
        }
        for ext in [
            "cr2", "cr3", "nef", "nrw", "arw", "srf", "sr2", "raf", "rw2", "orf", "dng", "pef",
            "rwl", "raw", "3fr", "erf", "kdc", "mrw", "iiq", "cap", "mef",
        ] {
            assert!(is_supported_format(ext), "RAW extension {ext}");
        }
        for ext in ["txt", "pdf", ""] {
            assert!(!is_supported_format(ext), "unsupported extension {ext:?}");
        }

        #[cfg(any(target_os = "macos", windows))]
        for ext in ["mp4", "mov", "m4v", "avi", "mkv", "heic", "heif"] {
            assert!(is_supported_format(ext), "platform extension {ext}");
        }
        #[cfg(not(any(target_os = "macos", windows)))]
        for ext in ["mp4", "mov", "m4v", "avi", "mkv", "heic", "heif"] {
            assert!(
                !is_supported_format(ext),
                "unsupported platform extension {ext}"
            );
        }
    }

    #[test]
    fn thumbnail_data_urls_use_png_and_jpeg_mime_types() {
        // Rendered tiles identify their actual image format so browsers decode each preview
        // correctly.
        let dir = std::env::temp_dir().join(format!("immich_shuttle_mime_{}", Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let png = dir.join("tile.png");
        let jpg = dir.join("tile.jpg");
        image::RgbImage::from_pixel(2, 3, image::Rgb([20, 40, 80]))
            .save(&png)
            .unwrap();
        fs::write(&jpg, jpeg_of(2, 3)).unwrap();

        let png_result = to_result("tile.png", &png).unwrap();
        let jpg_result = to_result("tile.jpg", &jpg).unwrap();
        assert!(png_result
            .data_url
            .as_deref()
            .unwrap()
            .starts_with("data:image/png;base64,"));
        assert!(jpg_result
            .data_url
            .as_deref()
            .unwrap()
            .starts_with("data:image/jpeg;base64,"));
        // The grid sizes each tile from these, so they must come from the image
        // itself rather than the requested bound.
        assert_eq!((png_result.width, png_result.height), (2, 3));
        assert_eq!((jpg_result.width, jpg_result.height), (2, 3));
        assert_eq!(png_result.path, "tile.png");

        let _ = fs::remove_dir_all(&dir);
    }
}
