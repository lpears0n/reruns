//! The clip library: `<clips_dir>/<game>/<timestamp>.mp4`, with thumbnails,
//! sprite sheets and durations cached in `$XDG_CACHE_HOME/reruns/thumbs/`.
//! Reading the library never decodes video; `generate` does that, from the
//! thumbnail pool.

use std::{
    hash::{DefaultHasher, Hash, Hasher},
    io::ErrorKind,
    path::{Path, PathBuf},
    sync::{Mutex, PoisonError},
    time::UNIX_EPOCH,
};

use anyhow::{Context, Result, bail};
use clip_core::{export::Slow, gst::ClockTime};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize)]
pub struct Clip {
    pub path: PathBuf,
    pub game: String,
    pub name: String,
    /// Unix time in milliseconds.
    pub created_ms: u64,
    pub size_bytes: u64,
    pub duration: Option<f64>,
    pub audio_tracks: usize,
    pub is_edit: bool,
    pub steam_app_id: Option<u32>,
    pub thumbnail: Option<PathBuf>,
    /// One row of evenly spaced frames for hover scrubbing.
    pub sprite: Option<PathBuf>,
    pub sprite_frames: usize,
    /// User-given name; the UI falls back to the game or time.
    pub title: Option<String>,
    pub favorite: bool,
    pub labels: Vec<String>,
    /// Moments marked while recording, in seconds from the start.
    pub markers: Vec<f64>,
    /// The first audio track is game and mic mixed (what players play);
    /// the sources' own tracks follow it, and are what the editor's levels
    /// set.
    pub mixed_audio: bool,
    /// The moment picked as the clip's picture, in seconds from the start;
    /// `thumbnail` is that frame when set.
    pub cover: Option<f64>,
}

/// Saved next to each clip as `<clip>.mp4.json`. The folder stays the
/// source of truth, so anything the user adds to a clip lives here too.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct ClipMeta {
    /// Stays with the clip when it is renamed or moved, so later APIs can
    /// name it without its path. Given at save, or the first time a clip
    /// without one is listed.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub id: String,
    pub game: String,
    pub steam_app_id: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub favorite: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub labels: Vec<String>,
    /// Moments marked with the marker hotkey, in seconds from the start.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub markers: Vec<f64>,
    /// The first audio track is every source mixed into one; the sources'
    /// own tracks follow (recordings with game audio and a mic).
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub mixed_audio: bool,
    /// The moment picked in the viewer as the clip's picture, in seconds.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cover: Option<f64>,
}

/// What the UI may change on a clip; `None` leaves a field alone.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct MetaPatch {
    /// `Some("")` clears the title.
    pub title: Option<String>,
    pub favorite: Option<bool>,
    pub labels: Option<Vec<String>>,
    /// A negative value clears it.
    pub cover: Option<f64>,
}

const MAX_TITLE: usize = 120;
const MAX_LABEL: usize = 40;
const MAX_LABELS: usize = 20;

impl ClipMeta {
    /// Apply a patch, tidying free text: trimmed, length-capped, labels
    /// de-duplicated case-insensitively and kept in the order given.
    pub fn apply(&mut self, patch: MetaPatch) {
        if let Some(t) = patch.title {
            let t: String = t.trim().chars().take(MAX_TITLE).collect();
            self.title = (!t.is_empty()).then_some(t);
        }
        if let Some(f) = patch.favorite {
            self.favorite = f;
        }
        if let Some(labels) = patch.labels {
            let mut out: Vec<String> = Vec::new();
            for l in labels {
                let l: String = l.trim().chars().take(MAX_LABEL).collect();
                if l.is_empty() || out.iter().any(|o| o.eq_ignore_ascii_case(&l)) {
                    continue;
                }
                out.push(l);
                if out.len() == MAX_LABELS {
                    break;
                }
            }
            self.labels = out;
        }
        if let Some(c) = patch.cover {
            self.cover = (c.is_finite() && c >= 0.0).then_some(c);
        }
    }
}

/// A new clip id: 128 random bits as hex.
pub fn new_id() -> String {
    crate::media_server::random_token()
}

/// Sidecars are read, changed and written whole. Every write holds this, so
/// two writers (a change from the page, an id given while listing, a clip
/// being saved) can't undo each other's work.
static SIDECARS: Mutex<()> = Mutex::new(());

fn sidecars() -> std::sync::MutexGuard<'static, ()> {
    SIDECARS.lock().unwrap_or_else(PoisonError::into_inner)
}

fn meta_path(clip: &Path) -> PathBuf {
    let mut p = clip.as_os_str().to_owned();
    p.push(".json");
    PathBuf::from(p)
}

/// Write a clip's whole sidecar, giving it an id if it has none.
pub fn write_meta(clip: &Path, meta: &ClipMeta) -> Result<()> {
    let _held = sidecars();
    if meta.id.is_empty() {
        let meta = ClipMeta {
            id: new_id(),
            ..meta.clone()
        };
        return write_sidecar(clip, &meta);
    }
    write_sidecar(clip, meta)
}

/// Whole or not at all (a temporary file moved over the old one): the
/// storage limit reads `favorite` from here and must never catch it
/// half-written. Hold `sidecars()` from the read this write is based on.
fn write_sidecar(clip: &Path, meta: &ClipMeta) -> Result<()> {
    clip_core::save::write_atomic(&meta_path(clip), serde_json::to_string(meta)?.as_bytes())?;
    Ok(())
}

/// The clip's sidecar after giving it an id, for clips saved before ids
/// existed. A sidecar that can't be read is left alone (`Default` comes
/// back, as `load` would show it).
fn with_id(clip: &Path, game: &str) -> ClipMeta {
    let _held = sidecars();
    let mut meta = match read_sidecar(clip) {
        Ok(Some(m)) => m,
        Ok(None) => ClipMeta {
            game: game.to_owned(),
            ..Default::default()
        },
        Err(_) => return ClipMeta::default(),
    };
    if meta.id.is_empty() {
        meta.id = new_id();
        if let Err(e) = write_sidecar(clip, &meta) {
            tracing::warn!("giving {} an id: {e:#}", clip.display());
        }
    }
    meta
}

/// Whether a clip is starred: `Some(false)` when it has no sidecar, `None`
/// when it has one that can't be read (in use, damaged), so a caller about
/// to delete it can play safe.
pub fn is_favorite(clip: &Path) -> Option<bool> {
    match std::fs::read_to_string(meta_path(clip)) {
        Ok(text) => serde_json::from_str::<ClipMeta>(&text)
            .ok()
            .map(|m| m.favorite),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some(false),
        Err(_) => None,
    }
}

pub fn read_meta(clip: &Path) -> Option<ClipMeta> {
    serde_json::from_str(&std::fs::read_to_string(meta_path(clip)).ok()?).ok()
}

/// `None` when the clip has no sidecar; an error when it has one that can't
/// be read (in use, damaged), which mustn't be written over.
fn read_sidecar(clip: &Path) -> Result<Option<ClipMeta>> {
    match std::fs::read_to_string(meta_path(clip)) {
        Ok(text) => Ok(Some(serde_json::from_str(&text)?)),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// File a clip under another game: the file and its sidecar move to that
/// game's folder under the same name, and its cached images go with it.
/// Never overwrites. Returns the clip as the page should now show it.
pub fn move_to_game(
    clips_dir: &Path,
    path: &Path,
    game: &str,
    steam_app_id: Option<u32>,
) -> Result<Clip> {
    let root = clips_dir.canonicalize().context("clips folder missing")?;
    let target = path.canonicalize().context("clip not found")?;
    if !target.starts_with(&root) || target.extension().is_none_or(|e| e != "mp4") {
        bail!("not a library clip: {}", path.display());
    }
    let folder = clip_core::save::sanitize(game);
    let mut parts = Path::new(&folder).components();
    let one_folder = matches!(
        (parts.next(), parts.next()),
        (Some(std::path::Component::Normal(_)), None)
    );
    if game.trim().is_empty() || !one_folder {
        bail!("not a game name: {game}");
    }
    let name = target.file_name().context("clip has no file name")?;
    // As `scan` will list it, which is what the image cache is keyed by.
    let to = clips_dir.join(&folder).join(name);
    if to.exists() || meta_path(&to).exists() {
        bail!("{game} already has a clip named {}", name.to_string_lossy());
    }

    let _held = sidecars();
    let mut meta = read_sidecar(&target)
        .context("the clip's details can't be read")?
        .unwrap_or_default();
    meta.game = game.to_owned();
    meta.steam_app_id = steam_app_id;
    if meta.id.is_empty() {
        meta.id = new_id();
    }
    std::fs::create_dir_all(to.parent().context("clip has no folder")?)?;
    // The new sidecar first: a clip that fails to move keeps its old one.
    write_sidecar(&to, &meta)?;
    if let Err(e) = std::fs::rename(&target, &to) {
        let _ = std::fs::remove_file(meta_path(&to));
        return Err(e).context("moving the clip");
    }
    let _ = std::fs::remove_file(meta_path(&target));
    if let Some(dir) = target.parent()
        && dir != root
    {
        let _ = std::fs::remove_dir(dir);
    }
    if let Ok((size, modified)) = file_times(&to) {
        let ext = image_ext();
        let (old, new) = (
            cache_files(path, size, modified, ext),
            cache_files(&to, size, modified, ext),
        );
        let cover = meta.cover.map(|at| (old.cover(at), new.cover(at)));
        for (a, b) in [
            (old.thumb, new.thumb),
            (old.sprite, new.sprite),
            (old.info, new.info),
        ]
        .into_iter()
        .chain(cover)
        {
            let _ = std::fs::rename(a, b);
        }
    }
    load_with(&to, &folder, meta)
}

/// Change a clip's user metadata, refusing anything outside the library.
/// Returns the clip as the UI should now show it.
pub fn update_meta(clips_dir: &Path, path: &Path, patch: MetaPatch) -> Result<Clip> {
    let root = clips_dir.canonicalize().context("clips folder missing")?;
    let target = path.canonicalize().context("clip not found")?;
    if !target.starts_with(&root) || target.extension().is_none_or(|e| e != "mp4") {
        bail!("not a library clip: {}", path.display());
    }
    let read = || {
        let mut meta = read_meta(&target).unwrap_or_else(|| ClipMeta {
            game: target
                .parent()
                .and_then(Path::file_name)
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default(),
            ..Default::default()
        });
        if meta.id.is_empty() {
            meta.id = new_id();
        }
        meta
    };
    let mut meta = read();
    let cover = meta.cover;
    meta.apply(patch.clone());
    if let Some(at) = meta.cover.filter(|_| meta.cover != cover) {
        // Before the sidecar names it: a frame that can't be read leaves the
        // clip as it was. The decode takes a while, so it runs before the
        // sidecar is read again to take the patch.
        make_cover(path, at)?;
    }
    let meta = {
        let _held = sidecars();
        let mut meta = read();
        meta.apply(patch);
        write_sidecar(&target, &meta)?;
        meta
    };
    let game = meta.game.clone();
    // Under the path the page knows it by: the canonical one can differ
    // (`\\?\C:\…` on Windows, a resolved symlink), and the page matches
    // clips by path.
    load_with(path, &game, meta)
}

/// Give an edit of `from` covering `start..end` (seconds) the same
/// metadata, with markers and cover moved onto the edit's own timeline.
/// `slow`: the export's slow-motion range, already clamped to the trim.
pub fn copy_meta(from: &Path, to: &Path, start: f64, end: f64, slow: Option<Slow>) {
    if let Some(mut m) = read_meta(from) {
        m.id = new_id();
        m.markers = trim_markers(&m.markers, start, end, slow);
        m.cover = m
            .cover
            .filter(|c| (start..=end).contains(c))
            .map(|c| edit_time(c, start, slow));
        // An edit has one audio track, already mixed at the chosen levels.
        m.mixed_audio = false;
        let _ = write_meta(to, &m);
    }
}

/// The markers inside `start..=end`, on the edit's timeline.
fn trim_markers(markers: &[f64], start: f64, end: f64, slow: Option<Slow>) -> Vec<f64> {
    markers
        .iter()
        .filter(|&&m| m >= start && m <= end)
        .map(|&m| edit_time(m, start, slow))
        .collect()
}

/// Where source second `t` plays in an edit starting at `start`: slow
/// motion stretches its range and moves everything after it later.
fn edit_time(t: f64, start: f64, slow: Option<Slow>) -> f64 {
    let Some(slow) = slow else { return t - start };
    let at = ClockTime::from_nseconds((t.max(0.0) * 1e9) as u64);
    slow.map(at).nseconds() as f64 / 1e9 - start
}

#[derive(Serialize, Deserialize)]
struct CachedInfo {
    duration: f64,
    audio_tracks: usize,
}

pub fn cache_dir() -> PathBuf {
    dirs::cache_dir()
        .unwrap_or_else(|| PathBuf::from("/tmp"))
        .join("reruns/thumbs")
}

/// A clip or screenshot file found on disk, without decoding it.
#[derive(Debug, Clone, Serialize)]
pub struct FileEntry {
    pub path: PathBuf,
    pub game: String,
    pub size: u64,
    pub modified_ms: u64,
    pub is_edit: bool,
}

/// Every `<clips_dir>/<game>/*.mp4`, cheaply (metadata only).
pub fn scan(clips_dir: &Path) -> Vec<FileEntry> {
    scan_ext(clips_dir, "mp4")
}

/// Screenshots (`<clips_dir>/<game>/*.png`), newest first.
pub fn screenshots(clips_dir: &Path) -> Vec<FileEntry> {
    let mut shots = scan_ext(clips_dir, "png");
    shots.sort_by_key(|s| std::cmp::Reverse(s.modified_ms));
    shots
}

fn scan_ext(clips_dir: &Path, ext: &str) -> Vec<FileEntry> {
    let mut out = Vec::new();
    let Ok(games) = std::fs::read_dir(clips_dir) else {
        return out;
    };
    for game in games.flatten() {
        let game_dir = game.path();
        if !game_dir.is_dir() {
            continue;
        }
        let game_name = game.file_name().to_string_lossy().into_owned();
        let Ok(files) = std::fs::read_dir(&game_dir) else {
            continue;
        };
        for f in files.flatten() {
            let path = f.path();
            if path.extension().is_none_or(|e| e != ext) {
                continue;
            }
            let Ok(meta) = f.metadata() else { continue };
            let modified_ms = meta
                .modified()
                .ok()
                .and_then(|m| m.duration_since(UNIX_EPOCH).ok())
                .map_or(0, |d| d.as_millis() as u64);
            out.push(FileEntry {
                is_edit: is_edit(&path),
                path,
                game: game_name.clone(),
                size: meta.len(),
                modified_ms,
            });
        }
    }
    out
}

/// Clips rendered by the trimmer are named `<stem>_edit.mp4` / `_editN.mp4`.
pub fn is_edit(path: &Path) -> bool {
    let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
        return false;
    };
    stem.rsplit_once("_edit")
        .is_some_and(|(_, n)| n.chars().all(|c| c.is_ascii_digit()))
}

/// All clips, newest first. Reads only the filesystem and the cache; call
/// it off the async runtime all the same (one stat and sidecar per clip).
pub fn list(clips_dir: &Path) -> Vec<Clip> {
    let mut clips: Vec<Clip> = scan(clips_dir)
        .into_iter()
        .filter_map(|f| {
            let user = read_meta(&f.path)
                .filter(|m| !m.id.is_empty())
                .unwrap_or_else(|| with_id(&f.path, &f.game));
            match load_with(&f.path, &f.game, user) {
                Ok(c) => Some(c),
                Err(e) => {
                    tracing::warn!("skipping {}: {e:#}", f.path.display());
                    None
                }
            }
        })
        .collect();
    clips.sort_by_key(|c| std::cmp::Reverse(c.created_ms));
    clips
}

/// Bumped whenever the generated images change shape or format.
const THUMB_VERSION: u32 = 4;

/// Cache files for a clip, keyed by path + size + mtime (so a rewritten
/// file gets new images) and the generator version. The image extension
/// follows the encoder this GStreamer has (WebP, or JPEG on Windows).
struct CacheFiles {
    thumb: PathBuf,
    sprite: PathBuf,
    info: PathBuf,
}

impl CacheFiles {
    /// The picked cover at `at` seconds: named by the moment, so a new pick
    /// is a new picture to the page rather than a stale cached one.
    fn cover(&self, at: f64) -> PathBuf {
        let stem = self.thumb.file_stem().unwrap_or_default().to_string_lossy();
        let ext = self.thumb.extension().unwrap_or_default().to_string_lossy();
        self.thumb
            .with_file_name(format!("{stem}.at{}.{ext}", (at * 1000.0).round() as u64))
    }
}

fn cache_files(path: &Path, size: u64, created_ms: u64, ext: &str) -> CacheFiles {
    let mut h = DefaultHasher::new();
    // Bump THUMB_VERSION when thumbnail generation changes.
    (THUMB_VERSION, path, size, created_ms).hash(&mut h);
    let key = format!("{:016x}", h.finish());
    let dir = cache_dir();
    CacheFiles {
        thumb: dir.join(format!("{key}.{ext}")),
        sprite: dir.join(format!("{key}.strip.{ext}")),
        info: dir.join(format!("{key}.json")),
    }
}

/// Extension the images are written with on this machine (cached: it needs
/// GStreamer's registry).
fn image_ext() -> &'static str {
    static EXT: std::sync::OnceLock<&'static str> = std::sync::OnceLock::new();
    EXT.get_or_init(|| clip_core::media::ImageFormat::available().extension())
}

fn file_times(path: &Path) -> Result<(u64, u64)> {
    let meta = std::fs::metadata(path)?;
    let created_ms = meta.modified()?.duration_since(UNIX_EPOCH)?.as_millis() as u64;
    Ok((meta.len(), created_ms))
}

/// Describe one clip file from the filesystem and the cache. Never decodes
/// video: `thumbnail`, `sprite` and `duration` are `None` until `generate`
/// has run for this file.
pub fn load(path: &Path, game: &str) -> Result<Clip> {
    load_with(path, game, read_meta(path).unwrap_or_default())
}

/// `load` with the sidecar already read.
fn load_with(path: &Path, game: &str, user: ClipMeta) -> Result<Clip> {
    let (size_bytes, created_ms) = file_times(path)?;
    let files = cache_files(path, size_bytes, created_ms, image_ext());
    let info = std::fs::read_to_string(&files.info)
        .ok()
        .and_then(|s| serde_json::from_str::<CachedInfo>(&s).ok());
    let cover = user.cover.map(|at| files.cover(at));
    // A picked cover not made here yet (the cache was cleared, the folder
    // came from another machine) counts as missing, so the pool makes it.
    let has_images =
        files.thumb.exists() && files.sprite.exists() && cover.as_ref().is_none_or(|c| c.exists());

    Ok(Clip {
        path: path.to_owned(),
        game: game.to_owned(),
        name: path
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default(),
        created_ms,
        size_bytes,
        duration: info.as_ref().map(|c| c.duration),
        audio_tracks: info.as_ref().map(|c| c.audio_tracks).unwrap_or(0),
        is_edit: is_edit(path),
        steam_app_id: user.steam_app_id,
        thumbnail: has_images.then(|| cover.unwrap_or_else(|| files.thumb.clone())),
        sprite: has_images.then(|| files.sprite.clone()),
        sprite_frames: clip_core::media::SPRITE_FRAMES,
        title: user.title,
        favorite: user.favorite,
        labels: user.labels,
        markers: user.markers,
        mixed_audio: user.mixed_audio,
        cover: user.cover,
    })
}

/// Whether `load` would come back complete for this file.
pub fn is_cached(clip: &Clip) -> bool {
    clip.thumbnail.is_some() && clip.duration.is_some()
}

/// Decode the clip and write its thumbnail, sprite sheet and info to the
/// cache. Slow (a second or two per clip); run it from the thumbnail pool.
pub fn generate(path: &Path) -> Result<()> {
    let (size_bytes, created_ms) = file_times(path)?;
    let info = clip_core::media::inspect(path)?;
    let files = cache_files(path, size_bytes, created_ms, info.format.extension());
    std::fs::create_dir_all(cache_dir())?;
    std::fs::write(&files.thumb, &info.thumbnail)?;
    std::fs::write(&files.sprite, &info.sprite)?;
    if let Some(at) = read_meta(path).and_then(|m| m.cover)
        && let Err(e) = make_cover(path, at)
    {
        // The usual frame instead, so the clip isn't left without a picture.
        tracing::warn!("cover of {}: {e:#}", path.display());
        std::fs::write(files.cover(at), &info.thumbnail)?;
    }
    let c = CachedInfo {
        duration: info.duration.seconds_f64(),
        audio_tracks: info.audio_tracks,
    };
    std::fs::write(&files.info, serde_json::to_string(&c)?)?;
    Ok(())
}

/// The frame at `at` seconds as the clip's picture, made once.
fn make_cover(path: &Path, at: f64) -> Result<()> {
    let (size_bytes, created_ms) = file_times(path)?;
    let file = cache_files(path, size_bytes, created_ms, image_ext()).cover(at);
    if !file.exists() {
        std::fs::create_dir_all(cache_dir())?;
        clip_core::save::write_atomic(&file, &clip_core::media::thumbnail_at(path, at)?)?;
    }
    Ok(())
}

/// A screenshot at card size, made on first request and cached like clip
/// thumbnails (keyed by path, size and time).
pub fn screenshot_thumb(path: &Path) -> Result<PathBuf> {
    let (size_bytes, created_ms) = file_times(path)?;
    let thumb = cache_files(path, size_bytes, created_ms, image_ext()).thumb;
    if !thumb.exists() {
        std::fs::create_dir_all(cache_dir())?;
        clip_core::save::write_atomic(&thumb, &clip_core::media::image_thumbnail(path)?)?;
    }
    Ok(thumb)
}

/// Where to render an edit of `source`: next to it when it's in the library,
/// otherwise in `<clips_dir>/Edits/`. Never overwrites.
pub fn edit_path(clips_dir: &Path, source: &Path) -> PathBuf {
    let in_library = matches!(
        (clips_dir.canonicalize(), source.canonicalize()),
        (Ok(root), Ok(src)) if src.starts_with(&root)
    );
    let dir = match source.parent() {
        Some(p) if in_library => p.to_owned(),
        _ => clips_dir.join("Edits"),
    };
    let stem = source
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "clip".into());
    let mut n = 1;
    loop {
        let suffix = if n == 1 {
            "edit".to_string()
        } else {
            format!("edit{n}")
        };
        let p = dir.join(format!("{stem}_{suffix}.mp4"));
        if !p.exists() && !clip_core::save::partial_path(&p).exists() {
            return p;
        }
        n += 1;
    }
}

/// Delete a clip or screenshot (to the desktop trash if `use_trash`),
/// refusing anything else and anything outside the clips folder.
pub fn delete(clips_dir: &Path, path: &Path, use_trash: bool) -> Result<()> {
    let root = clips_dir.canonicalize().context("clips folder missing")?;
    let target = path.canonicalize().context("clip not found")?;
    if !target.starts_with(&root) || target.extension().is_none_or(|e| e != "mp4" && e != "png") {
        bail!("not a clip: {}", path.display());
    }
    let _ = std::fs::remove_file(meta_path(&target));
    if use_trash {
        trash::delete(&target).with_context(|| format!("moving {} to trash", target.display()))?;
    } else {
        std::fs::remove_file(&target)?;
    }
    // Remove the game folder once it's empty.
    if let Some(dir) = target.parent()
        && dir != root
    {
        let _ = std::fs::remove_dir(dir);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn patch_tidies_user_fields() {
        let mut m = ClipMeta::default();
        m.apply(MetaPatch {
            title: Some("  Ace  ".into()),
            favorite: Some(true),
            labels: Some(vec![
                "clutch".into(),
                " Clutch ".into(),
                "".into(),
                "funny".into(),
            ]),
            cover: Some(7.25),
        });
        assert_eq!(m.title.as_deref(), Some("Ace"));
        assert!(m.favorite);
        assert_eq!(m.labels, ["clutch", "funny"]);
        assert_eq!(m.cover, Some(7.25));

        // Untouched fields stay; an empty title clears it.
        m.apply(MetaPatch {
            title: Some("".into()),
            ..Default::default()
        });
        assert_eq!(m.title, None);
        assert!(m.favorite);
        assert_eq!(m.labels, ["clutch", "funny"]);
        assert_eq!(m.cover, Some(7.25));

        // A negative cover clears it.
        m.apply(MetaPatch {
            cover: Some(-1.0),
            ..Default::default()
        });
        assert_eq!(m.cover, None);
    }

    #[test]
    fn meta_round_trips_without_noise() {
        let m = ClipMeta {
            game: "Hades".into(),
            ..Default::default()
        };
        let json = serde_json::to_string(&m).unwrap();
        assert_eq!(json, r#"{"game":"Hades","steam_app_id":null}"#);
        let back: ClipMeta = serde_json::from_str(r#"{"game":"Hades"}"#).unwrap();
        assert_eq!(back, m);
    }

    #[test]
    fn markers_follow_the_trim() {
        assert_eq!(
            trim_markers(&[1.0, 4.5, 9.0, 12.0], 4.0, 10.0, None),
            [0.5, 5.0]
        );
        assert!(trim_markers(&[1.0], 2.0, 3.0, None).is_empty());

        let dir = std::env::temp_dir().join(format!("reruns-markers-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (src, out) = (dir.join("a.mp4"), dir.join("a_edit.mp4"));
        let m = ClipMeta {
            game: "Hades".into(),
            markers: vec![3.0, 8.0],
            mixed_audio: true,
            cover: Some(4.5),
            ..Default::default()
        };
        write_meta(&src, &m).unwrap();
        copy_meta(&src, &out, 2.0, 6.0, None);
        let copied = read_meta(&out).unwrap();
        assert_eq!(copied.game, "Hades");
        assert_eq!(copied.markers, [1.0]);
        // The cover moves with the trim, and goes when trimmed away.
        assert_eq!(copied.cover, Some(2.5));
        copy_meta(&src, &out, 5.0, 6.0, None);
        assert_eq!(read_meta(&out).unwrap().cover, None);
        // Seconds 2-4 at half speed: a marker inside lands twice as far in,
        // and the cover and marker after it two seconds later.
        let slow = Slow {
            from: ClockTime::from_seconds(2),
            to: ClockTime::from_seconds(4),
            factor: 2.0,
        };
        copy_meta(&src, &out, 0.0, 10.0, Some(slow));
        let slowed = read_meta(&out).unwrap();
        assert_eq!(slowed.markers, [4.0, 10.0]);
        assert_eq!(slowed.cover, Some(6.5));
        copy_meta(&src, &out, 2.0, 6.0, None);
        // The recording starts with game and mic mixed; an edit has one
        // track, already mixed.
        std::fs::write(&src, b"x").unwrap();
        clip_core::init().unwrap(); // `load` asks GStreamer for the image format
        assert!(load(&src, "Hades").unwrap().mixed_audio);
        assert!(!copied.mixed_audio);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn listed_clips_get_an_id_that_stays() {
        let dir = std::env::temp_dir().join(format!("reruns-ids-{}", std::process::id()));
        let game = dir.join("Hades");
        std::fs::create_dir_all(&game).unwrap();
        let [bare, starred, damaged, edit] =
            ["a.mp4", "b.mp4", "c.mp4", "b_edit.mp4"].map(|f| game.join(f));
        for clip in [&bare, &starred, &damaged] {
            std::fs::write(clip, b"x").unwrap();
        }
        write_sidecar(
            &starred,
            &ClipMeta {
                game: "Hades".into(),
                favorite: true,
                ..Default::default()
            },
        )
        .unwrap();
        std::fs::write(meta_path(&damaged), "{").unwrap();
        clip_core::init().unwrap(); // `load` asks GStreamer for the image format

        assert_eq!(list(&dir).len(), 3);
        let (a, b) = (read_meta(&bare).unwrap(), read_meta(&starred).unwrap());
        assert_eq!((a.game.as_str(), a.id.len()), ("Hades", 32));
        assert!(b.favorite && !b.id.is_empty() && b.id != a.id);
        // A sidecar that can't be read isn't replaced.
        assert_eq!(std::fs::read_to_string(meta_path(&damaged)).unwrap(), "{");

        list(&dir);
        assert_eq!(read_meta(&bare).unwrap().id, a.id);
        // An edit is a clip of its own.
        copy_meta(&starred, &edit, 0.0, 1.0, None);
        assert_ne!(read_meta(&edit).unwrap().id, b.id);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn moves_a_clip_to_another_game_with_its_details() {
        let dir = std::env::temp_dir().join(format!("reruns-move-{}", std::process::id()));
        let (from, to) = (dir.join("Rainbow Six"), dir.join("Siege"));
        std::fs::create_dir_all(&from).unwrap();
        std::fs::create_dir_all(&to).unwrap();
        let clip = from.join("a.mp4");
        std::fs::write(&clip, b"x").unwrap();
        write_sidecar(
            &clip,
            &ClipMeta {
                id: "abc".into(),
                game: "Rainbow Six".into(),
                favorite: true,
                ..Default::default()
            },
        )
        .unwrap();
        std::fs::write(to.join("taken.mp4"), b"x").unwrap();
        clip_core::init().unwrap(); // `load` asks GStreamer for the image format

        let mut bad = vec!["", " "];
        if cfg!(windows) {
            bad.extend([r"..\..\b", r"C:\b"]);
        }
        for name in bad {
            assert!(move_to_game(&dir, &clip, name, None).is_err(), "{name:?}");
        }
        let moved = move_to_game(&dir, &clip, "Siege", Some(359550)).unwrap();
        assert_eq!(moved.path, to.join("a.mp4"));
        assert_eq!(
            (moved.game.as_str(), moved.steam_app_id),
            ("Siege", Some(359550))
        );
        let meta = read_meta(&moved.path).unwrap();
        assert!(meta.favorite && meta.id == "abc");
        // The old folder goes once it's empty.
        assert!(!clip.exists() && !meta_path(&clip).exists() && !from.exists());

        // Nothing is written over.
        std::fs::create_dir_all(&from).unwrap();
        std::fs::write(from.join("taken.mp4"), b"y").unwrap();
        assert!(move_to_game(&dir, &from.join("taken.mp4"), "Siege", None).is_err());
        assert_eq!(std::fs::read(to.join("taken.mp4")).unwrap(), b"x");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn screenshots_are_listed_and_deleted_but_nothing_else() {
        let dir = std::env::temp_dir().join(format!("reruns-shots-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("Hades")).unwrap();
        for f in ["shot.png", "clip.mp4", "notes.txt"] {
            std::fs::write(dir.join("Hades").join(f), b"x").unwrap();
        }
        let shots = screenshots(&dir);
        assert_eq!(shots.len(), 1);
        assert_eq!(
            (shots[0].game.as_str(), shots[0].path.file_name().unwrap()),
            ("Hades", "shot.png".as_ref())
        );
        assert!(delete(&dir, &dir.join("Hades/notes.txt"), false).is_err());
        delete(&dir, &dir.join("Hades/shot.png"), false).unwrap();
        assert!(screenshots(&dir).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn recognises_edits() {
        assert!(is_edit(Path::new("a/2026-10-28_15-01-16_edit.mp4")));
        assert!(is_edit(Path::new("a/2026-10-28_15-01-16_edit3.mp4")));
        assert!(!is_edit(Path::new("a/2026-10-28_15-01-16.mp4")));
        assert!(!is_edit(Path::new("a/my_editing_session.mp4")));
    }
}
