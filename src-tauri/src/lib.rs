use gst::prelude::*;
use gstreamer as gst;
#[cfg(target_os = "linux")]
use libloading::Library;
use lofty::config::{ParseOptions, WriteOptions};
use lofty::file::{AudioFile, FileType, TaggedFileExt};
use lofty::flac::FlacFile;
use lofty::id3::v2::{Id3v2Tag, Id3v2Version};
use lofty::iff::wav::WavFile;
use lofty::mp4::{Ilst, Mp4File};
use lofty::mpeg::MpegFile;
use lofty::ogg::{OpusFile, VorbisComments, VorbisFile};
use lofty::picture::{MimeType, Picture, PictureType};
use lofty::probe::Probe;
use lofty::tag::{Accessor, ItemKey, MergeTag, SplitTag, Tag, TagExt, TagType};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::collections::hash_map::DefaultHasher;
use std::collections::{HashMap, HashSet};
#[cfg(target_os = "linux")]
use std::ffi::CStr;
use std::fs;
use std::hash::{Hash, Hasher};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write};
#[cfg(target_os = "linux")]
use std::os::raw::{c_char, c_int, c_uint, c_void};
#[cfg(unix)]
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::Mutex;
#[cfg(any(target_os = "windows", test))]
use std::sync::MutexGuard;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tauri::{AppHandle, Emitter, Manager, State};

#[cfg(target_os = "windows")]
mod cd_windows;
mod gapless;
mod ignored_tracks;
mod library_scan;
mod listening_stats;
mod listening_time;
mod lyrics_edits;
#[cfg(not(target_os = "windows"))]
mod mpris;
mod portable_history;
mod updates;
#[cfg(target_os = "windows")]
mod windows_media_controls;

#[cfg(not(target_os = "windows"))]
use mpris::MprisState as MediaControls;
#[cfg(target_os = "windows")]
use windows_media_controls::WindowsMediaControls as MediaControls;

const SUPPORTED_EXTENSIONS: &[&str] = &["flac", "mp3", "ogg", "opus", "wav", "m4a"];
const SUPPORTED_VIDEO_EXTENSIONS: &[&str] = &["mp4", "mkv", "webm", "mov", "m4v", "avi"];
const COVER_IMAGE_EXTENSIONS: &[&str] = &["jpg", "jpeg", "png", "webp"];
const PREFERRED_COVER_NAMES: &[&str] = &["cover", "folder", "front", "album"];
const MAX_FOLDER_COVER_BYTES: u64 = 25 * 1024 * 1024;
const MAX_LYRICS_BYTES: u64 = 1024 * 1024;
const GENRE_SCOPE_ALBUM: &str = "album";
const GENRE_SCOPE_ARTIST: &str = "artist";
const MUSICBRAINZ_USER_AGENT: &str = "Cassette/0.1.0-beta.13 (local music player; contact: none)";
const SUPPORTED_TAG_FORMATS_LABEL: &str = "FLAC, MP3, Ogg/Vorbis, Opus, WAV, and M4A/AAC";

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct Track {
    id: String,
    file_path: String,
    file_name: String,
    extension: String,
    title: String,
    artist: Option<String>,
    album: Option<String>,
    album_artist: Option<String>,
    genres: Vec<String>,
    track_number: Option<u32>,
    disc_number: Option<u32>,
    year: Option<u16>,
    duration_seconds: Option<u32>,
    modified_time: Option<i64>,
    file_size: Option<i64>,
    scanned_at: Option<i64>,
    cover_art_path: Option<String>,
    lyrics_path: Option<String>,
    lyrics_kind: Option<String>,
    is_favorite: bool,
    play_count: i64,
    last_played_at: Option<i64>,
}

#[derive(Debug, Default)]
struct TrackMetadata {
    title: Option<String>,
    artist: Option<String>,
    album: Option<String>,
    album_artist: Option<String>,
    genres: Vec<String>,
    track_number: Option<u32>,
    disc_number: Option<u32>,
    year: Option<u16>,
    duration_seconds: Option<u32>,
    embedded_cover_art: Option<EmbeddedCoverArt>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct UpdateTrackTagsRequest {
    track_id: String,
    title: Option<String>,
    artist: Option<String>,
    album: Option<String>,
    album_artist: Option<String>,
    genre: Option<String>,
    year: Option<u16>,
    track_number: Option<u32>,
    disc_number: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
struct TrackTagValues {
    title: Option<String>,
    artist: Option<String>,
    album: Option<String>,
    album_artist: Option<String>,
    genre: Option<String>,
    year: Option<u16>,
    track_number: Option<u32>,
    disc_number: Option<u32>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct TrackTagEditorData {
    track: Track,
    file_values: TrackTagValues,
    detected_format: String,
    genre_override_active: bool,
    tag_editing_supported: bool,
    unsupported_reason: Option<String>,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(tag = "mode", content = "value", rename_all = "camelCase")]
enum TagFieldUpdate<T> {
    Unchanged,
    Set(T),
    Clear,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct UpdateAlbumTagsRequest {
    album_id: String,
    album: TagFieldUpdate<String>,
    album_artist: TagFieldUpdate<String>,
    artist: TagFieldUpdate<String>,
    genre: TagFieldUpdate<String>,
    year: TagFieldUpdate<u16>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct SharedTagValue<T> {
    mixed: bool,
    value: Option<T>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct AlbumSharedTagValues {
    album: SharedTagValue<String>,
    album_artist: SharedTagValue<String>,
    artist: SharedTagValue<String>,
    genre: SharedTagValue<String>,
    year: SharedTagValue<u16>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct AlbumTagEditorTrack {
    track: Track,
    detected_format: Option<String>,
    editable: bool,
    exclusion_reason: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct AlbumTagEditorData {
    album_id: String,
    tracks: Vec<AlbumTagEditorTrack>,
    editable_track_count: usize,
    excluded_track_count: usize,
    shared_values: AlbumSharedTagValues,
    genre_override_active: bool,
    preflight_errors: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct AlbumTagUpdateProgress {
    phase: String,
    completed: usize,
    total: usize,
    file_name: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct AlbumTagTrackResult {
    track_id: String,
    file_name: String,
    status: String,
    message: String,
    backup_path: Option<String>,
    recovery_path: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct AlbumTagUpdateResult {
    outcome: String,
    summary: String,
    updated_tracks: Vec<Track>,
    track_results: Vec<AlbumTagTrackResult>,
}

#[derive(Debug)]
struct EmbeddedCoverArt {
    extension: &'static str,
    data: Vec<u8>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct VideoEntry {
    id: String,
    file_path: String,
    file_name: String,
    title: String,
    artist: Option<String>,
    video_type: String,
    source: String,
    release_or_collection: Option<String>,
    year: Option<u16>,
    venue: Option<String>,
    city: Option<String>,
    country: Option<String>,
    description_or_notes: Option<String>,
    duration_seconds: Option<u32>,
    thumbnail_path: Option<String>,
    last_position_seconds: u32,
    play_count: i64,
    last_played_at: Option<i64>,
    created_at: i64,
    updated_at: i64,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct VideoLibrary {
    videos: Vec<VideoEntry>,
    last_video_folder: Option<String>,
    last_video_scanned_at: Option<i64>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct VideoInfoUpdate {
    title: String,
    artist: Option<String>,
    video_type: String,
    release_or_collection: Option<String>,
    year: Option<u16>,
    venue: Option<String>,
    city: Option<String>,
    country: Option<String>,
    description_or_notes: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct DvdDetectResult {
    found: bool,
    device_path: Option<String>,
    readable: bool,
    error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct DvdTitle {
    number: u32,
    duration: Option<String>,
    duration_seconds: Option<u32>,
    chapters: Option<u32>,
    likely_main_title: bool,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct DvdTitleScanResult {
    source_type: String,
    source_path: String,
    titles: Vec<DvdTitle>,
    raw_output: Option<String>,
    error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct DvdImportEvent {
    output_folder: Option<String>,
    output_path: Option<String>,
    title_number: Option<u32>,
    message: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct DvdImportMetadata {
    title: String,
    artist: String,
    video_type: String,
    release_or_collection: Option<String>,
    year: Option<u16>,
    venue: Option<String>,
    city: Option<String>,
    country: Option<String>,
    description_or_notes: Option<String>,
    output_filename: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct DvdImportResult {
    video: VideoEntry,
    output_folder: String,
    output_path: String,
}

#[derive(Debug, Clone)]
struct CachedCoverArt {
    path: String,
    priority: CoverArtPriority,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum CoverArtPriority {
    FolderFallback,
    FolderNamed,
    Embedded,
}

#[derive(Debug)]
struct FolderCoverArt {
    path: PathBuf,
    extension: &'static str,
    priority: CoverArtPriority,
}

#[derive(Debug)]
struct LyricsFile {
    path: PathBuf,
    kind: &'static str,
    source: &'static str,
    fetched_at: Option<i64>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct TrackLyrics {
    path: String,
    kind: String,
    text: String,
    source: String,
    fetched_at: Option<i64>,
    track_path: Option<String>,
    selected_track_name: Option<String>,
    selected_artist_name: Option<String>,
    selected_album_name: Option<String>,
    offset_seconds: f64,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct AutoLyricsResult {
    status: String,
    lyrics: Option<TrackLyrics>,
    results: Vec<LrclibLyricsResult>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LrclibLyricsResult {
    track_name: String,
    artist_name: String,
    album_name: Option<String>,
    duration_seconds: Option<f64>,
    has_synced_lyrics: bool,
    has_plain_lyrics: bool,
    synced_lyrics: Option<String>,
    plain_lyrics: Option<String>,
    title_match: String,
    artist_match: String,
    duration_difference_seconds: Option<i64>,
    source: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct CdRipTrack {
    number: u32,
    duration: Option<String>,
    duration_seconds: Option<u32>,
    status: Option<String>,
    output_filename: Option<String>,
    error: Option<String>,
    warning: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct CdDetectResult {
    drive_found: bool,
    disc_found: bool,
    disc_key: Option<String>,
    tracks: Vec<CdRipTrack>,
    raw_output: String,
    error: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct CdRipResult {
    output_folder: String,
    tracks: Vec<CdRipTrack>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CdRipMetadataTrack {
    number: u32,
    title: String,
    artist: String,
    disc_number: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CdRipCover {
    source: String,
    path: String,
    mime_type: String,
    extension: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CdRipMetadata {
    album_artist: String,
    album_title: String,
    year: String,
    genre: String,
    disc_number: Option<u32>,
    cover: Option<CdRipCover>,
    tracks: Vec<CdRipMetadataTrack>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct CdMetadataRelease {
    id: String,
    title: String,
    artist: String,
    date: Option<String>,
    year: Option<String>,
    country: Option<String>,
    format: Option<String>,
    label: Option<String>,
    catalog_number: Option<String>,
    track_count: u32,
    disc_number: Option<u32>,
    tracks: Vec<CdRipMetadataTrack>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct CdMetadataLookupResult {
    disc_id: String,
    toc: String,
    releases: Vec<CdMetadataRelease>,
    error: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct CdCoverLookupResult {
    found: bool,
    cover: Option<CdRipCover>,
    message: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct CdRipEvent {
    output_folder: Option<String>,
    track_number: Option<u32>,
    output_filename: Option<String>,
    output_path: Option<String>,
    message: Option<String>,
}

#[derive(Debug, Clone)]
struct PreparedCdCover {
    data: Vec<u8>,
    mime_type: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LrclibLyrics {
    track_name: Option<String>,
    artist_name: Option<String>,
    album_name: Option<String>,
    duration: Option<f64>,
    plain_lyrics: Option<String>,
    synced_lyrics: Option<String>,
}

#[derive(Debug)]
struct FoundLyrics {
    kind: &'static str,
    text: String,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LyricsCacheMetadata {
    track_path: String,
    lyrics_kind: String,
    source: String,
    fetched_at: i64,
    selected_track_name: Option<String>,
    selected_artist_name: Option<String>,
    selected_album_name: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct PlaybackStatus {
    file_path: Option<String>,
    is_playing: bool,
    has_ended: bool,
    position_seconds: f64,
    duration_seconds: Option<f64>,
    volume: f64,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct VideoPlaybackStatus {
    video_id: Option<String>,
    file_path: Option<String>,
    is_playing: bool,
    has_ended: bool,
    position_seconds: u64,
    duration_seconds: Option<u64>,
    volume: f64,
    has_video_window: bool,
    is_fullscreen: bool,
    backend: String,
    error: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct VideoCodecInfo {
    container: Option<String>,
    video_codec: Option<String>,
    audio_codec: Option<String>,
    resolution: Option<String>,
    duration_seconds: Option<u32>,
    error: Option<String>,
}

#[derive(Debug, Default)]
struct PlaybackState {
    playbin: Option<gst::Element>,
    gapless: gapless::Gapless,
    current_path: Option<String>,
    is_playing: bool,
    has_ended: bool,
    pending_eos: bool,
    stream_started: bool,
    stream_changed: bool,
    stream_group: Option<gst::GroupId>,
    end_observation: Option<PlaybackEndObservation>,
}

#[derive(Debug)]
struct PlaybackEndObservation {
    position: gst::ClockTime,
    duration: gst::ClockTime,
    since: Instant,
}

fn confirmed_stalled_playback_end(
    observation: &mut Option<PlaybackEndObservation>,
    timing: Option<(gst::ClockTime, gst::ClockTime)>,
    now: Instant,
) -> bool {
    let Some((position, duration)) = timing.filter(|(position, duration)| {
        *position > gst::ClockTime::ZERO
            && *duration > gst::ClockTime::ZERO
            && duration.nseconds().saturating_sub(position.nseconds()) <= 50_000_000
    }) else {
        *observation = None;
        return false;
    };

    if let Some(previous) = observation {
        if previous.position == position && previous.duration == duration {
            return now.duration_since(previous.since) >= Duration::from_secs(2);
        }
    }
    *observation = Some(PlaybackEndObservation {
        position,
        duration,
        since: now,
    });
    false
}

// Windows does not permit renaming a file while playbin's source has it open.
// Keep the playback lock for the entire replacement/rollback transaction so a
// concurrent play, pause, or seek cannot change the session being restored.
#[cfg(any(target_os = "windows", test))]
struct TagEditPlaybackRelease<'a> {
    playback: MutexGuard<'a, PlaybackState>,
    path: String,
    position: gst::ClockTime,
    was_playing: bool,
    had_ended: bool,
}

#[cfg(any(target_os = "windows", test))]
impl TagEditPlaybackRelease<'_> {
    fn restore(mut self) -> Result<(), String> {
        let result = (|| {
            let playbin = self
                .playback
                .playbin
                .as_ref()
                .ok_or_else(|| "Playback backend disappeared during tag editing.".to_owned())?
                .clone();
            set_gst_state(&playbin, gst::State::Null)?;
            wait_for_gst_state(&playbin, gst::State::Null)?;
            self.playback.reset_stream_tracking();
            self.playback.gapless.reset();
            let uri = gst::glib::filename_to_uri(Path::new(&self.path), None)
                .map_err(|error| format!("Could not restore playback URI: {error}"))?;
            playbin.set_property("uri", uri.as_str());
            set_gst_state(&playbin, gst::State::Paused)?;
            wait_for_gst_state(&playbin, gst::State::Paused)?;
            if self.position > gst::ClockTime::ZERO {
                playbin
                    .seek_simple(
                        gst::SeekFlags::FLUSH | gst::SeekFlags::KEY_UNIT,
                        self.position,
                    )
                    .map_err(|error| format!("Could not restore playback position: {error}"))?;
            }
            if self.was_playing {
                set_gst_state(&playbin, gst::State::Playing)?;
            }
            self.playback.wait_for_playback_start(&playbin)?;
            Ok(())
        })();
        self.playback.end_observation = None;
        if result.is_ok() {
            self.playback.is_playing = self.was_playing;
            self.playback.has_ended = self.had_ended;
        } else {
            self.playback.is_playing = false;
            self.playback.has_ended = false;
            self.playback.pending_eos = false;
        }
        result
    }
}

#[cfg(any(target_os = "windows", test))]
fn release_playback_for_tag_edit<'a>(
    playback: &'a Mutex<PlaybackState>,
    targets: &[PathBuf],
) -> Result<Option<TagEditPlaybackRelease<'a>>, String> {
    let mut playback = playback
        .lock()
        .map_err(|_| "Playback state is unavailable.".to_owned())?;
    playback.refresh()?;
    let Some(current_path) = playback.current_path.clone() else {
        return Ok(None);
    };
    let Some(canonical_current) = Path::new(&current_path).canonicalize().ok() else {
        return Ok(None);
    };
    let queued_path = playback
        .gapless
        .armed_path()
        .and_then(|path| Path::new(&path).canonicalize().ok());
    if !targets
        .iter()
        .filter_map(|target| target.canonicalize().ok())
        .any(|target| target == canonical_current || queued_path.as_ref() == Some(&target))
    {
        return Ok(None);
    }
    let Some(playbin) = playback.playbin.as_ref() else {
        return Ok(None);
    };
    let position = playbin
        .query_position::<gst::ClockTime>()
        .unwrap_or(gst::ClockTime::ZERO);
    let snapshot = (
        current_path,
        position,
        playback.is_playing,
        playback.has_ended,
    );
    let release_result = set_gst_state(playbin, gst::State::Null)
        .and_then(|()| wait_for_gst_state(playbin, gst::State::Null));
    if let Err(error) = release_result {
        // Do not proceed to replacement unless the file handle is proven closed.
        let release = TagEditPlaybackRelease {
            playback,
            path: snapshot.0,
            position: snapshot.1,
            was_playing: snapshot.2,
            had_ended: snapshot.3,
        };
        let restore = release.restore();
        return Err(match restore {
            Ok(()) => error,
            Err(restore_error) => {
                format!("{error}; playback restoration also failed: {restore_error}")
            }
        });
    }
    playback.gapless.reset();
    drain_playback_bus(playbin);
    Ok(Some(TagEditPlaybackRelease {
        playback,
        path: snapshot.0,
        position: snapshot.1,
        was_playing: snapshot.2,
        had_ended: snapshot.3,
    }))
}

#[derive(Debug, Default)]
struct VideoPlaybackState {
    child: Option<Child>,
    ipc_path: Option<PathBuf>,
    log_path: Option<PathBuf>,
    current_video_id: Option<String>,
    current_path: Option<String>,
    is_playing: bool,
    has_ended: bool,
    position_seconds: u64,
    duration_seconds: Option<u64>,
    volume: f64,
    has_video_window: bool,
    is_fullscreen: bool,
    request_id: u64,
    last_error: Option<String>,
}

#[derive(Debug, Clone)]
struct VideoProgressSnapshot {
    video_id: String,
    position_seconds: u64,
    has_ended: bool,
}

#[derive(Debug, Default)]
struct TrackLyricsSettings {
    offset_seconds: f64,
    preferred_source: Option<String>,
}

#[derive(Debug, Default)]
struct GenreAssignmentMaps {
    albums: HashMap<String, Vec<String>>,
    artists: HashMap<String, Vec<String>>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct LibraryCache {
    tracks: Vec<Track>,
    album_covers: HashMap<String, String>,
    playlists: Vec<Playlist>,
    last_scanned_folder: Option<String>,
    last_scanned_at: Option<i64>,
    folders: Vec<library_scan::FolderScanReport>,
    unavailable_track_ids: HashSet<String>,
    ignored_track_ids: HashSet<String>,
    recovery_notice: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct Playlist {
    id: String,
    name: String,
    created_at: i64,
    updated_at: i64,
    track_ids: Vec<String>,
}

struct LibraryDatabase {
    connection: Connection,
    recovery_notice: Option<String>,
}

#[derive(Debug)]
enum LibraryOpenError {
    Directory(io::Error),
    Sqlite(rusqlite::Error),
}

impl std::fmt::Display for LibraryOpenError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Directory(error) => write!(
                formatter,
                "Could not create the library data folder: {error}"
            ),
            Self::Sqlite(error) => {
                write!(formatter, "Could not open the library database: {error}")
            }
        }
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct PlaybackHistory {
    play_count: i64,
    last_played_at: Option<i64>,
}

#[derive(Debug, Default)]
struct TagWriteState {
    active_paths: HashSet<String>,
}

struct ImportedDvdVideo {
    video: VideoEntry,
    output_folder: String,
    output_path: String,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct PlatformCapabilities {
    os: &'static str,
    linux_notifications: bool,
    mpris: bool,
    cd_ripping: bool,
    dvd_video: bool,
}

struct LinuxPlaybackNotificationState {
    #[cfg(target_os = "linux")]
    request_sender: Option<std::sync::mpsc::Sender<LinuxPlaybackNotificationRequest>>,
    #[cfg(target_os = "linux")]
    startup_error: Option<String>,
}

#[cfg(target_os = "linux")]
struct LinuxPlaybackNotificationRequest {
    title: String,
    body: String,
    response: std::sync::mpsc::SyncSender<Result<(), String>>,
}

impl LinuxPlaybackNotificationState {
    fn new() -> Self {
        #[cfg(target_os = "linux")]
        {
            let (request_sender, request_receiver) = std::sync::mpsc::channel();
            return match std::thread::Builder::new()
                .name("cassette-notifications".to_owned())
                .spawn(move || playback_notification_worker(request_receiver))
            {
                Ok(_) => Self {
                    request_sender: Some(request_sender),
                    startup_error: None,
                },
                Err(error) => Self {
                    request_sender: None,
                    startup_error: Some(error.to_string()),
                },
            };
        }

        #[cfg(not(target_os = "linux"))]
        Self {}
    }
}

#[tauri::command]
fn get_platform_capabilities() -> PlatformCapabilities {
    let is_linux = cfg!(target_os = "linux");

    PlatformCapabilities {
        os: std::env::consts::OS,
        linux_notifications: is_linux,
        mpris: is_linux,
        cd_ripping: cfg!(any(target_os = "linux", target_os = "windows")),
        dvd_video: is_linux,
    }
}

#[tauri::command]
fn get_library_cache(library: State<'_, Mutex<LibraryDatabase>>) -> Result<LibraryCache, String> {
    let library = library
        .lock()
        .map_err(|_| "Library cache is unavailable.".to_owned())?;

    library.load_cache()
}

#[tauri::command]
async fn set_album_cover(
    album_id: String,
    image_path: Option<String>,
    app: AppHandle,
) -> Result<HashMap<String, String>, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let directory = app
            .path()
            .app_data_dir()
            .map_err(|error| format!("Could not find Cassette's artwork directory: {error}"))?
            .join("cover-art");
        let image = image_path
            .as_deref()
            .map(|path| read_custom_cover(Path::new(path)))
            .transpose()?;
        let library = app.state::<Mutex<LibraryDatabase>>();
        let mut library = library
            .lock()
            .map_err(|_| "Library cache is unavailable.")?;
        let covers = library.set_album_cover(&album_id, &directory, image)?;
        drop(library);
        #[cfg(target_os = "windows")]
        refresh_current_media_track(&app, move |track| album_key_for_track(track) == album_id);
        Ok(covers)
    })
    .await
    .map_err(|error| format!("Could not save album artwork: {error}"))?
}

fn read_custom_cover(path: &Path) -> Result<(Vec<u8>, &'static str), String> {
    if !path.is_file() {
        return Err("Select an existing JPEG, PNG, or WebP image.".into());
    }
    let mut data = Vec::new();
    fs::File::open(path)
        .and_then(|file| file.take(MAX_FOLDER_COVER_BYTES + 1).read_to_end(&mut data))
        .map_err(|error| format!("Could not read the selected cover: {error}"))?;
    if data.len() as u64 > MAX_FOLDER_COVER_BYTES {
        return Err("Choose an image smaller than 25 MB.".into());
    }
    let (format, extension) = match image::guess_format(&data) {
        Ok(image::ImageFormat::Jpeg) => (image::ImageFormat::Jpeg, "jpg"),
        Ok(image::ImageFormat::Png) => (image::ImageFormat::Png, "png"),
        Ok(image::ImageFormat::WebP) => (image::ImageFormat::WebP, "webp"),
        _ => return Err("Select a valid JPEG, PNG, or WebP image.".into()),
    };
    let mut reader = image::ImageReader::with_format(io::Cursor::new(&data), format);
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(6000);
    limits.max_image_height = Some(6000);
    limits.max_alloc = Some(192 * 1024 * 1024);
    reader.limits(limits);
    reader.decode().map_err(|error| match error {
        image::ImageError::Limits(_) => {
            "Choose an image no larger than 6000 × 6000 pixels.".to_owned()
        }
        _ => "Could not decode the selected image.".to_owned(),
    })?;
    Ok((data, extension))
}

fn playback_notification_replacement_id(replacement_id: Option<u32>) -> u32 {
    replacement_id.unwrap_or_default()
}

fn record_playback_notification_id(
    last_notification_id: &mut Option<u32>,
    notification_id: u32,
) -> Result<(), String> {
    if notification_id == 0 {
        *last_notification_id = None;
        return Err("Desktop notification service returned an invalid zero ID.".to_owned());
    }

    *last_notification_id = Some(notification_id);
    Ok(())
}

#[cfg(target_os = "linux")]
fn send_playback_notification_over_dbus(
    connection: &zbus::blocking::Connection,
    title: &str,
    body: &str,
    replacement_id: Option<u32>,
) -> zbus::Result<u32> {
    use zbus::zvariant::Value;

    let proxy = zbus::blocking::Proxy::new(
        connection,
        "org.freedesktop.Notifications",
        "/org/freedesktop/Notifications",
        "org.freedesktop.Notifications",
    )?;
    let actions: Vec<&str> = Vec::new();
    let mut hints = HashMap::new();
    hints.insert("desktop-entry", Value::from("io.github.atilla.cassette"));
    hints.insert("transient", Value::from(true));
    hints.insert("urgency", Value::from(1_u8));

    proxy.call(
        "Notify",
        &(
            "Cassette",
            playback_notification_replacement_id(replacement_id),
            "",
            title,
            body,
            actions,
            hints,
            -1_i32,
        ),
    )
}

#[cfg(target_os = "linux")]
fn playback_notification_worker(
    requests: std::sync::mpsc::Receiver<LinuxPlaybackNotificationRequest>,
) {
    let mut connection: Option<zbus::blocking::Connection> = None;
    let mut last_notification_id = None;

    for request in requests {
        if connection.is_none() {
            match zbus::blocking::Connection::session() {
                Ok(new_connection) => connection = Some(new_connection),
                Err(error) => {
                    let _ = request.response.send(Err(format!(
                        "Desktop notification service is unavailable: {error}"
                    )));
                    continue;
                }
            }
        }

        let result = send_playback_notification_over_dbus(
            connection
                .as_ref()
                .expect("notification connection was initialized"),
            &request.title,
            &request.body,
            last_notification_id,
        );
        let result = match result {
            Ok(notification_id) => {
                record_playback_notification_id(&mut last_notification_id, notification_id)
            }
            Err(error) => {
                connection = None;
                last_notification_id = None;
                Err(format!("Desktop notification service failed: {error}"))
            }
        };
        let _ = request.response.send(result);
    }
}

#[tauri::command]
fn send_linux_playback_notification(
    title: String,
    body: String,
    notifications: State<'_, LinuxPlaybackNotificationState>,
) -> Result<(), String> {
    #[cfg(target_os = "linux")]
    {
        // Keep one process-owned D-Bus connection so the desktop sees a
        // stable sender for playback notifications. The worker serializes
        // rapid playback/test requests so each request replaces the ID
        // returned by the immediately preceding one.
        let request_sender = notifications.request_sender.as_ref().ok_or_else(|| {
            format!(
                "Desktop notification service is unavailable: {}",
                notifications
                    .startup_error
                    .as_deref()
                    .unwrap_or("notification worker could not be initialized")
            )
        })?;
        let (response, response_receiver) = std::sync::mpsc::sync_channel(1);
        request_sender
            .send(LinuxPlaybackNotificationRequest {
                title,
                body,
                response,
            })
            .map_err(|_| "Desktop notification service worker stopped unexpectedly.".to_owned())?;
        response_receiver.recv().map_err(|_| {
            "Desktop notification service worker stopped without returning a result.".to_owned()
        })?
    }

    #[cfg(not(target_os = "linux"))]
    {
        let _ = (title, body, notifications);
        Err(
            "Desktop notifications are available only on Linux in Cassette 0.1.0-beta.13."
                .to_owned(),
        )
    }
}

#[cfg(test)]
mod playback_notification_tests {
    use super::{playback_notification_replacement_id, record_playback_notification_id};

    #[test]
    fn first_playback_notification_does_not_replace_an_unrelated_id() {
        assert_eq!(playback_notification_replacement_id(None), 0);
    }

    #[test]
    fn later_playback_notification_replaces_the_returned_id() {
        assert_eq!(playback_notification_replacement_id(Some(42)), 42);
    }

    #[test]
    fn server_replacement_id_supersedes_a_stale_requested_id() {
        let mut last_notification_id = Some(42);
        record_playback_notification_id(&mut last_notification_id, 84).expect("new server ID");

        assert_eq!(
            playback_notification_replacement_id(last_notification_id),
            84
        );
    }

    #[test]
    fn zero_server_id_clears_the_previous_replacement_id() {
        let mut last_notification_id = Some(42);

        assert!(record_playback_notification_id(&mut last_notification_id, 0).is_err());
        assert_eq!(last_notification_id, None);
    }
}

#[tauri::command]
fn get_video_library(library: State<'_, Mutex<LibraryDatabase>>) -> Result<VideoLibrary, String> {
    let library = library
        .lock()
        .map_err(|_| "Library cache is unavailable.".to_owned())?;

    library.video_library()
}

#[tauri::command]
async fn scan_video_folder(
    folder_path: String,
    app: AppHandle,
    library: State<'_, Mutex<LibraryDatabase>>,
) -> Result<VideoLibrary, String> {
    let root_path = PathBuf::from(folder_path);

    if !root_path.exists() {
        return Err("Selected video folder does not exist.".into());
    }

    if !root_path.is_dir() {
        return Err("Selected video path is not a folder.".into());
    }

    let scan_root = root_path.clone();
    let thumbnail_dir = app
        .path()
        .app_data_dir()
        .ok()
        .map(|path| path.join("video-thumbnails"));
    let scanned_at = unix_timestamp();
    let mut videos = tauri::async_runtime::spawn_blocking(move || {
        scan_video_directory_root(&scan_root, scanned_at, thumbnail_dir.as_deref())
    })
    .await
    .map_err(|error| format!("Could not scan video folder: {error}"))??;

    let mut library = library
        .lock()
        .map_err(|_| "Library cache is unavailable.".to_owned())?;
    library.replace_videos(&root_path, &mut videos, scanned_at)?;
    library.video_library()
}

#[tauri::command]
fn update_video_info(
    video_id: String,
    info: VideoInfoUpdate,
    library: State<'_, Mutex<LibraryDatabase>>,
) -> Result<VideoEntry, String> {
    let library = library
        .lock()
        .map_err(|_| "Library cache is unavailable.".to_owned())?;

    library.update_video_info(&video_id, info)
}

#[tauri::command]
fn update_video_progress(
    video_id: String,
    last_position_seconds: u32,
    increment_play_count: bool,
    library: State<'_, Mutex<LibraryDatabase>>,
) -> Result<VideoEntry, String> {
    let library = library
        .lock()
        .map_err(|_| "Library cache is unavailable.".to_owned())?;

    library.update_video_progress(&video_id, last_position_seconds, increment_play_count)
}

#[tauri::command]
async fn play_video(
    video_id: String,
    start_position_seconds: Option<f64>,
    video_playback: State<'_, Mutex<VideoPlaybackState>>,
    library: State<'_, Mutex<LibraryDatabase>>,
    playback: State<'_, Mutex<PlaybackState>>,
    media_controls: State<'_, MediaControls>,
) -> Result<VideoPlaybackStatus, String> {
    let video = {
        let library = library
            .lock()
            .map_err(|_| "Library cache is unavailable.".to_owned())?;

        library
            .video_by_id(&video_id)?
            .ok_or_else(|| "Video is not in the library.".to_owned())?
    };

    if let Ok(mut playback) = playback.lock() {
        let status = playback.pause()?;
        media_controls.update_playback(
            status.is_playing,
            status.position_seconds as u64,
            status.volume,
        );
    }

    let mut video_playback = video_playback
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());

    video_playback.play(&video, start_position_seconds)
}

#[tauri::command]
fn pause_video(
    video_playback: State<'_, Mutex<VideoPlaybackState>>,
) -> Result<VideoPlaybackStatus, String> {
    let mut video_playback = video_playback
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());

    video_playback.pause()
}

#[tauri::command]
fn resume_video(
    video_playback: State<'_, Mutex<VideoPlaybackState>>,
) -> Result<VideoPlaybackStatus, String> {
    let mut video_playback = video_playback
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());

    video_playback.resume()
}

#[tauri::command]
fn stop_video(
    video_playback: State<'_, Mutex<VideoPlaybackState>>,
    library: State<'_, Mutex<LibraryDatabase>>,
) -> Result<VideoPlaybackStatus, String> {
    save_active_video_progress(&video_playback, &library, false)?;

    let mut video_playback = video_playback
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());

    video_playback.stop()
}

#[tauri::command]
fn seek_video(
    position_seconds: f64,
    video_playback: State<'_, Mutex<VideoPlaybackState>>,
) -> Result<VideoPlaybackStatus, String> {
    let mut video_playback = video_playback
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());

    video_playback.seek(position_seconds)
}

#[tauri::command]
fn set_video_volume(
    volume: f64,
    video_playback: State<'_, Mutex<VideoPlaybackState>>,
) -> Result<VideoPlaybackStatus, String> {
    let mut video_playback = video_playback
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());

    video_playback.set_volume(volume)
}

#[tauri::command]
fn get_video_state(
    video_playback: State<'_, Mutex<VideoPlaybackState>>,
    library: State<'_, Mutex<LibraryDatabase>>,
) -> Result<VideoPlaybackStatus, String> {
    let (status, closed_progress) = {
        let mut video_playback = video_playback
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let closed_progress = video_playback.refresh();

        (video_playback.status(), closed_progress)
    };

    if let Some(progress) = closed_progress {
        save_video_progress_snapshot(&library, &progress)?;
    }

    Ok(status)
}

#[tauri::command]
fn get_video_position(
    video_playback: State<'_, Mutex<VideoPlaybackState>>,
    library: State<'_, Mutex<LibraryDatabase>>,
) -> Result<VideoPlaybackStatus, String> {
    get_video_state(video_playback, library)
}

#[tauri::command]
fn bring_video_window_to_front(
    video_playback: State<'_, Mutex<VideoPlaybackState>>,
) -> Result<VideoPlaybackStatus, String> {
    let mut video_playback = video_playback
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    video_playback.bring_to_front()?;

    Ok(video_playback.status())
}

#[tauri::command]
fn fullscreen_video_window(
    video_playback: State<'_, Mutex<VideoPlaybackState>>,
) -> Result<VideoPlaybackStatus, String> {
    let mut video_playback = video_playback
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    video_playback.toggle_fullscreen()?;

    Ok(video_playback.status())
}

#[tauri::command]
fn close_video_window(
    video_playback: State<'_, Mutex<VideoPlaybackState>>,
    library: State<'_, Mutex<LibraryDatabase>>,
) -> Result<VideoPlaybackStatus, String> {
    save_active_video_progress(&video_playback, &library, false)?;
    let mut video_playback = video_playback
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    video_playback.stop()
}

#[tauri::command]
fn get_video_codec_info(
    video_id: String,
    library: State<'_, Mutex<LibraryDatabase>>,
) -> Result<VideoCodecInfo, String> {
    let video = {
        let library = library
            .lock()
            .map_err(|_| "Library cache is unavailable.".to_owned())?;

        library
            .video_by_id(&video_id)?
            .ok_or_else(|| "Video is not in the library.".to_owned())?
    };

    Ok(ffprobe_video_codec_info(Path::new(&video.file_path)))
}

#[tauri::command]
async fn detect_dvd() -> Result<DvdDetectResult, String> {
    #[cfg(target_os = "linux")]
    {
        return tauri::async_runtime::spawn_blocking(detect_dvd_blocking)
            .await
            .map_err(|error| format!("Could not detect DVD: {error}"));
    }

    #[cfg(not(target_os = "linux"))]
    Err(
        "DVD detection and import are available only on Linux in Cassette 0.1.0-beta.13."
            .to_owned(),
    )
}

#[tauri::command]
async fn scan_dvd_titles(source: String) -> Result<DvdTitleScanResult, String> {
    #[cfg(target_os = "linux")]
    {
        return tauri::async_runtime::spawn_blocking(move || scan_dvd_titles_blocking(source))
            .await
            .map_err(|error| format!("Could not scan DVD titles: {error}"))?;
    }

    #[cfg(not(target_os = "linux"))]
    {
        let _ = source;
        Err(
            "DVD detection and import are available only on Linux in Cassette 0.1.0-beta.13."
                .to_owned(),
        )
    }
}

#[tauri::command]
async fn import_dvd_title(
    source: String,
    title_number: u32,
    output_folder: String,
    metadata: DvdImportMetadata,
    app: AppHandle,
    library: State<'_, Mutex<LibraryDatabase>>,
) -> Result<DvdImportResult, String> {
    #[cfg(target_os = "linux")]
    {
        let imported = tauri::async_runtime::spawn_blocking(move || {
            import_dvd_title_blocking(source, title_number, output_folder, metadata, app)
        })
        .await
        .map_err(|error| format!("Could not import DVD title: {error}"))??;

        let mut library = library
            .lock()
            .map_err(|_| "Library cache is unavailable.".to_owned())?;
        let video = library.upsert_video(imported.video)?;

        return Ok(DvdImportResult {
            video,
            output_folder: imported.output_folder,
            output_path: imported.output_path,
        });
    }

    #[cfg(not(target_os = "linux"))]
    {
        let _ = (source, title_number, output_folder, metadata, app, library);
        Err(
            "DVD detection and import are available only on Linux in Cassette 0.1.0-beta.13."
                .to_owned(),
        )
    }
}

#[tauri::command]
async fn scan_library(
    root: String,
    append: Option<bool>,
    app: AppHandle,
) -> Result<Vec<Track>, String> {
    library_scan::run_scan(root, append.unwrap_or(false), None, None, app)
        .await
        .map(library_scan::ScanResult::into_tracks)
}

fn plan_import_folders(
    selected: &Path,
    append: bool,
    primary: &Path,
    mut extras: Vec<PathBuf>,
) -> Result<(Vec<PathBuf>, Option<PathBuf>), String> {
    let added = if append && primary != selected {
        let target = selected.canonicalize().map_err(|error| {
            format!(
                "Could not open music folder {}: {error}",
                selected.display()
            )
        })?;
        let already_in_library = std::iter::once(primary)
            .chain(extras.iter().map(PathBuf::as_path))
            .filter_map(|root| root.canonicalize().ok())
            .any(|root| canonical_path_is_within_root(&target, &root));
        if already_in_library {
            None
        } else {
            extras.push(selected.to_path_buf());
            Some(selected.to_path_buf())
        }
    } else {
        None
    };
    // A missing import can return later. Keep its registration and favorites
    // while refreshing the folders that are currently present.
    Ok((extras, added))
}

#[derive(Default)]
struct LibraryScanLock(Mutex<()>);

#[tauri::command]
fn get_track_tag_editor_data(
    track_id: String,
    library: State<'_, Mutex<LibraryDatabase>>,
) -> Result<TrackTagEditorData, String> {
    let (track, roots, genre_assignments) = {
        let library = library
            .lock()
            .map_err(|_| "Library cache is unavailable.".to_owned())?;
        let track = library
            .track_by_id(&track_id)?
            .ok_or_else(|| "Track is not in the library cache.".to_owned())?;
        let roots = library.active_library_roots()?;
        let genre_assignments = library.genre_assignments()?;

        (track, roots, genre_assignments)
    };
    let target_path = validated_cached_track_path(&track, &roots)?;
    let tagged_file = read_tagged_file(&target_path)?;
    let file_values = track_tag_values_from_file(&tagged_file);
    let assessment = tag_editing_assessment(&target_path, &tagged_file);
    let genre_override_active =
        genre_override_active_for_values(&file_values, &track, &genre_assignments);

    Ok(TrackTagEditorData {
        track,
        file_values,
        detected_format: assessment.detected_format,
        genre_override_active,
        tag_editing_supported: assessment.plan.is_some(),
        unsupported_reason: assessment.unsupported_reason,
    })
}

#[tauri::command]
fn get_album_tag_editor_data(
    album_id: String,
    library: State<'_, Mutex<LibraryDatabase>>,
) -> Result<AlbumTagEditorData, String> {
    let (tracks, roots, genre_assignments) = {
        let library = library
            .lock()
            .map_err(|_| "Library cache is unavailable.".to_owned())?;
        let tracks = cached_album_tracks(&library, &album_id)?;
        let roots = library.active_library_roots()?;
        let genre_assignments = library.genre_assignments()?;

        (tracks, roots, genre_assignments)
    };

    let mut editor_tracks = Vec::with_capacity(tracks.len());
    let mut editable_values = Vec::new();
    let mut preflight_errors = Vec::new();

    for track in tracks {
        let inspection = validated_cached_track_path(&track, &roots).and_then(|path| {
            let tagged_file = read_tagged_file(&path)?;
            let assessment = tag_editing_assessment(&path, &tagged_file);
            Ok((assessment, track_tag_values_from_file(&tagged_file)))
        });

        match inspection {
            Ok((assessment, values)) if assessment.plan.is_some() => {
                editable_values.push(values);
                editor_tracks.push(AlbumTagEditorTrack {
                    track,
                    detected_format: Some(assessment.detected_format),
                    editable: true,
                    exclusion_reason: None,
                });
            }
            Ok((assessment, _)) => editor_tracks.push(AlbumTagEditorTrack {
                track,
                detected_format: Some(assessment.detected_format),
                editable: false,
                exclusion_reason: assessment.unsupported_reason,
            }),
            Err(error) => {
                preflight_errors.push(format!("{}: {error}", track.file_name));
                editor_tracks.push(AlbumTagEditorTrack {
                    track,
                    detected_format: None,
                    editable: false,
                    exclusion_reason: Some(error),
                });
            }
        }
    }

    let editable_track_count = editor_tracks.iter().filter(|item| item.editable).count();
    let excluded_track_count = editor_tracks.len().saturating_sub(editable_track_count);
    if editable_track_count == 0 && preflight_errors.is_empty() {
        preflight_errors.push(format!(
            "This album has no safely editable tracks. Supported formats are {SUPPORTED_TAG_FORMATS_LABEL}."
        ));
    }

    let genre_override_active = editor_tracks.iter().any(|item| {
        genre_assignments
            .albums
            .contains_key(&album_key_for_track(&item.track))
            || genre_assignments
                .artists
                .contains_key(&artist_key_for_track(&item.track))
    });

    Ok(AlbumTagEditorData {
        album_id,
        tracks: editor_tracks,
        editable_track_count,
        excluded_track_count,
        shared_values: shared_album_tag_values(&editable_values),
        genre_override_active,
        preflight_errors,
    })
}

#[tauri::command]
async fn update_album_tags(
    request: UpdateAlbumTagsRequest,
    app: AppHandle,
) -> Result<AlbumTagUpdateResult, String> {
    tauri::async_runtime::spawn_blocking(move || update_album_tags_blocking(request, &app))
        .await
        .map_err(|error| format!("Could not update album tags: {error}"))?
}

fn update_album_tags_blocking(
    request: UpdateAlbumTagsRequest,
    app: &AppHandle,
) -> Result<AlbumTagUpdateResult, String> {
    let scan_lock = app.state::<LibraryScanLock>();
    let _scan = scan_lock
        .0
        .lock()
        .map_err(|_| "Library scanning is unavailable.")?;
    let library = app.state::<Mutex<LibraryDatabase>>();
    let playback = app.state::<Mutex<PlaybackState>>();
    let tag_writes = app.state::<Mutex<TagWriteState>>();
    #[cfg(target_os = "windows")]
    let mut released_playback = None;
    let mut progress = |phase: &str, completed: usize, total: usize, file_name: Option<String>| {
        emit_album_tag_progress(app, phase, completed, total, file_name);
    };
    let mut hook = |stage| {
        #[cfg(target_os = "windows")]
        if let AlbumBatchStage::BeforeBatchReplace(paths) = stage {
            released_playback = release_playback_for_tag_edit(playback.inner(), &paths)?;
        }
        #[cfg(not(target_os = "windows"))]
        let _ = stage;
        Ok(())
    };
    let batch_result = update_album_tags_batch_with_hook(
        &request,
        library.inner(),
        tag_writes.inner(),
        app.path()
            .app_data_dir()
            .ok()
            .map(|path| path.join("cover-art")),
        &mut hook,
        &mut progress,
    );
    #[cfg(target_os = "windows")]
    let restoration = released_playback
        .take()
        .map(TagEditPlaybackRelease::restore)
        .transpose()
        .map(|_| ());
    #[cfg(not(target_os = "windows"))]
    let restoration: Result<(), String> = Ok(());
    let mut result = match batch_result {
        Ok(result) => result,
        Err(error) => {
            return Err(match restoration {
                Ok(()) => error,
                Err(restore_error) => {
                    format!("{error}; playback restoration also failed: {restore_error}")
                }
            });
        }
    };
    if let Err(error) = restoration {
        result.outcome = "recovery_required".to_owned();
        result.summary = format!(
            "{} Tags may have changed, but the loaded track could not be restored: {error}",
            result.summary
        );
    }

    refresh_media_control_tags(app, &result.updated_tracks);

    Ok(result)
}

#[tauri::command]
async fn update_track_tags(
    request: UpdateTrackTagsRequest,
    changed_fields: Vec<String>,
    app: AppHandle,
) -> Result<Track, String> {
    tauri::async_runtime::spawn_blocking(move || {
        update_track_tags_blocking(request, changed_fields, &app)
    })
    .await
    .map_err(|error| format!("Could not update track tags: {error}"))?
}

fn update_track_tags_blocking(
    request: UpdateTrackTagsRequest,
    changed_fields: Vec<String>,
    app: &AppHandle,
) -> Result<Track, String> {
    let scan_lock = app.state::<LibraryScanLock>();
    let _scan = scan_lock
        .0
        .lock()
        .map_err(|_| "Library scanning is unavailable.")?;
    let library = app.state::<Mutex<LibraryDatabase>>();
    #[cfg(target_os = "windows")]
    let playback = app.state::<Mutex<PlaybackState>>();
    let tag_writes = app.state::<Mutex<TagWriteState>>();
    validate_update_track_tags_request(&request)?;
    let mask = tag_field_mask_from_names(&changed_fields)?;

    let (cached_track, roots) = {
        let library = library
            .lock()
            .map_err(|_| "Library cache is unavailable.".to_owned())?;
        let track = library
            .track_by_id(&request.track_id)?
            .ok_or_else(|| "Track is not in the library cache.".to_owned())?;
        (track, library.active_library_roots()?)
    };
    let target_path = validated_cached_track_path(&cached_track, &roots)?;
    validate_album_target_preflight(&cached_track, &target_path)?;
    let canonical_key = target_path.to_string_lossy().into_owned();
    let _write_guard = TagWriteGuard::new(&tag_writes, canonical_key)?;
    #[cfg(target_os = "windows")]
    let mut released_playback = None;
    let write_result =
        update_track_tags_file_masked_with_hook(&target_path, &request, mask, &mut |stage| {
            #[cfg(target_os = "windows")]
            if stage == TagWriteStage::AfterTemporaryVerification {
                released_playback = release_playback_for_tag_edit(
                    playback.inner(),
                    std::slice::from_ref(&target_path),
                )?;
            }
            #[cfg(not(target_os = "windows"))]
            let _ = stage;
            Ok(())
        });
    #[cfg(target_os = "windows")]
    let restoration = released_playback
        .take()
        .map(TagEditPlaybackRelease::restore)
        .transpose()
        .map(|_| ());
    #[cfg(not(target_os = "windows"))]
    let restoration: Result<(), String> = Ok(());
    if let Err(error) = write_result {
        return Err(match restoration {
            Ok(()) => error,
            Err(restore_error) => {
                format!("{error}; playback restoration also failed: {restore_error}")
            }
        });
    }

    let scanned_at = unix_timestamp();
    let mut updated_track = rescan_single_track_after_tag_write(
        &PathBuf::from(&cached_track.file_path),
        scanned_at,
        app.path()
            .app_data_dir()
            .ok()
            .map(|path| path.join("cover-art")),
        cached_track.cover_art_path.clone(),
    )?;

    {
        let mut library = library
            .lock()
            .map_err(|_| "Library cache is unavailable.".to_owned())?;
        library.update_cached_track(&mut updated_track)?;
    }

    refresh_media_control_tags(app, std::slice::from_ref(&updated_track));

    if let Err(error) = restoration {
        return Err(format!(
            "Tags were saved and the library was refreshed, but the loaded track could not be restored: {error}"
        ));
    }
    Ok(updated_track)
}

fn refresh_media_control_tags(app: &AppHandle, updated_tracks: &[Track]) {
    let edited_paths: HashSet<_> = updated_tracks
        .iter()
        .map(|track| track.file_path.clone())
        .collect();
    refresh_current_media_track(app, move |track| edited_paths.contains(&track.file_path));
}

fn refresh_current_media_track(
    app: &AppHandle,
    matches: impl FnOnce(&Track) -> bool + Send + 'static,
) {
    let app_for_update = app.clone();
    let _ = app.run_on_main_thread(move || {
        let playback = app_for_update.state::<Mutex<PlaybackState>>();
        let Ok(playback) = playback.try_lock() else {
            return;
        };
        let Some(path) = playback.current_path.as_deref() else {
            return;
        };
        let library = app_for_update.state::<Mutex<LibraryDatabase>>();
        let updated = library.lock().ok().and_then(|library| {
            let track = library.track_by_id(path).ok().flatten()?;
            matches(&track).then(|| MediaTrack::for_library_track(&track, &library))
        });
        if let Some(track) = updated {
            app_for_update
                .state::<MediaControls>()
                .update_track(Some(track), playback.is_playing);
        }
    });
}

#[tauri::command]
fn toggle_track_favorite(
    id: String,
    library: State<'_, Mutex<LibraryDatabase>>,
) -> Result<bool, String> {
    let library = library
        .lock()
        .map_err(|_| "Library cache is unavailable.".to_owned())?;

    library.toggle_favorite(&id)
}

#[tauri::command]
fn set_tracks_favorite(
    track_ids: Vec<String>,
    favorite: bool,
    library: State<'_, Mutex<LibraryDatabase>>,
) -> Result<(), String> {
    let mut library = library
        .lock()
        .map_err(|_| "Library cache is unavailable.")?;
    let transaction = library
        .connection
        .transaction()
        .map_err(|error| error.to_string())?;
    for id in track_ids {
        write_track_favorite(&transaction, &id, favorite)?;
    }
    transaction
        .commit()
        .map_err(|error| format!("Could not save favorites: {error}"))
}

fn write_track_favorite(
    transaction: &rusqlite::Transaction<'_>,
    id: &str,
    favorite: bool,
) -> Result<(), String> {
    let changed = transaction
        .execute(
            "UPDATE tracks SET is_favorite = ?2 WHERE id = ?1",
            params![id, favorite],
        )
        .map_err(|error| format!("Could not update favorite state: {error}"))?;
    if changed == 0 {
        return Err("Track is not in the library cache.".to_owned());
    }
    let save = if favorite {
        "INSERT OR IGNORE INTO track_favorites (track_id) VALUES (?1)"
    } else {
        "DELETE FROM track_favorites WHERE track_id = ?1"
    };
    transaction
        .execute(save, [id])
        .map_err(|error| format!("Could not save favorite state: {error}"))?;
    Ok(())
}

#[tauri::command(async)]
fn record_track_play(
    id: String,
    event_id: String,
    library: State<'_, Mutex<LibraryDatabase>>,
) -> Result<Track, String> {
    // Transfers can hold the library lock while verifying a large library.
    // Date the qualifying play on receipt, not after waiting for that lock.
    let played_at = unix_timestamp();
    let mut library = library
        .lock()
        .map_err(|_| "Library cache is unavailable.".to_owned())?;

    library.record_play_at(&id, &event_id, played_at)
}

#[tauri::command]
fn set_album_genres(
    album_id: String,
    genres: Vec<String>,
    library: State<'_, Mutex<LibraryDatabase>>,
) -> Result<Vec<Track>, String> {
    let library = library
        .lock()
        .map_err(|_| "Library cache is unavailable.".to_owned())?;

    library.set_genres(GENRE_SCOPE_ALBUM, &album_id, genres)
}

#[tauri::command]
fn set_artist_genres(
    artist_name: String,
    genres: Vec<String>,
    library: State<'_, Mutex<LibraryDatabase>>,
) -> Result<Vec<Track>, String> {
    let library = library
        .lock()
        .map_err(|_| "Library cache is unavailable.".to_owned())?;
    let artist_key = artist_key_for_name(&artist_name);

    library.set_genres(GENRE_SCOPE_ARTIST, &artist_key, genres)
}

#[tauri::command]
fn create_playlist(
    name: String,
    library: State<'_, Mutex<LibraryDatabase>>,
) -> Result<Playlist, String> {
    let library = library
        .lock()
        .map_err(|_| "Library cache is unavailable.".to_owned())?;

    library.create_playlist(&name)
}

#[tauri::command]
fn rename_playlist(
    playlist_id: String,
    name: String,
    library: State<'_, Mutex<LibraryDatabase>>,
) -> Result<Playlist, String> {
    let library = library
        .lock()
        .map_err(|_| "Library cache is unavailable.".to_owned())?;

    library.rename_playlist(&playlist_id, &name)
}

#[tauri::command]
fn delete_playlist(
    playlist_id: String,
    library: State<'_, Mutex<LibraryDatabase>>,
) -> Result<(), String> {
    let library = library
        .lock()
        .map_err(|_| "Library cache is unavailable.".to_owned())?;

    library.delete_playlist(&playlist_id)
}

#[tauri::command]
fn add_track_to_playlist(
    playlist_id: String,
    track_id: String,
    library: State<'_, Mutex<LibraryDatabase>>,
) -> Result<Playlist, String> {
    let library = library
        .lock()
        .map_err(|_| "Library cache is unavailable.".to_owned())?;

    library.add_track_to_playlist(&playlist_id, &track_id)
}

#[tauri::command]
fn add_tracks_to_playlist(
    playlist_id: Option<String>,
    new_name: Option<String>,
    track_ids: Vec<String>,
    library: State<'_, Mutex<LibraryDatabase>>,
) -> Result<Playlist, String> {
    let library = library
        .lock()
        .map_err(|_| "Library cache is unavailable.")?;
    library.add_selected_tracks_to_playlist(playlist_id.as_deref(), new_name.as_deref(), &track_ids)
}

#[tauri::command]
fn remove_track_from_playlist(
    playlist_id: String,
    track_id: String,
    library: State<'_, Mutex<LibraryDatabase>>,
) -> Result<Playlist, String> {
    let library = library
        .lock()
        .map_err(|_| "Library cache is unavailable.".to_owned())?;

    library.remove_track_from_playlist(&playlist_id, &track_id)
}

#[tauri::command]
fn move_playlist_track(
    playlist_id: String,
    track_id: String,
    direction: String,
    library: State<'_, Mutex<LibraryDatabase>>,
) -> Result<Playlist, String> {
    let library = library
        .lock()
        .map_err(|_| "Library cache is unavailable.".to_owned())?;

    library.move_playlist_track(&playlist_id, &track_id, &direction)
}

#[tauri::command]
fn read_track_lyrics(
    track_path: String,
    app: AppHandle,
    library: State<'_, Mutex<LibraryDatabase>>,
) -> Result<Option<TrackLyrics>, String> {
    let (track, settings) = {
        let library = library
            .lock()
            .map_err(|_| "Library cache is unavailable.")?;
        if let Some(lyrics) = library.edited_lyrics(&track_path)? {
            return Ok(Some(lyrics));
        }
        (
            library.track_by_id(&track_path)?,
            library.lyrics_settings(&track_path)?,
        )
    };
    let track_path = track
        .as_ref()
        .map(|track| PathBuf::from(&track.file_path))
        .unwrap_or_else(|| PathBuf::from(&track_path));
    let track_title = track
        .as_ref()
        .map(|track| track.title.clone())
        .unwrap_or_else(|| title_from_path(&track_path));
    let local_lyrics_file = || {
        track
            .as_ref()
            .and_then(cached_lyrics_file)
            .or_else(|| lyrics_file_for_track(&track_path, &track_title))
    };
    let cached_lrclib_file = || {
        track
            .as_ref()
            .and_then(|track| app_lyrics_file_for_track(&app, track))
    };
    let lyrics_file = match settings.preferred_source.as_deref() {
        Some("cached_lrclib") => cached_lrclib_file().or_else(local_lyrics_file),
        Some("local") => local_lyrics_file().or_else(cached_lrclib_file),
        _ => local_lyrics_file().or_else(cached_lrclib_file),
    };

    Ok(lyrics_file.and_then(|lyrics_file| read_lyrics_file(lyrics_file, settings.offset_seconds)))
}

#[tauri::command]
async fn auto_find_track_lyrics(
    track_path: String,
    replace_cached: bool,
    app: AppHandle,
    library: State<'_, Mutex<LibraryDatabase>>,
) -> Result<AutoLyricsResult, String> {
    let (track, offset_seconds) = {
        let library = library
            .lock()
            .map_err(|_| "Library cache is unavailable.".to_owned())?;

        let track = library
            .track_by_id(&track_path)?
            .ok_or_else(|| "Track is not in the library cache.".to_owned())?;
        let offset_seconds = library
            .lyrics_settings(&track_path)
            .unwrap_or_default()
            .offset_seconds;

        (track, offset_seconds)
    };
    let local_lyrics = cached_lyrics_file(&track)
        .or_else(|| lyrics_file_for_track(Path::new(&track.file_path), &track.title))
        .and_then(|lyrics_file| read_lyrics_file(lyrics_file, offset_seconds));

    if let Some(lyrics) = local_lyrics.filter(|_| !replace_cached) {
        return Ok(AutoLyricsResult {
            status: "existing".to_owned(),
            lyrics: Some(lyrics),
            results: Vec::new(),
        });
    }

    let cached_lyrics = app_lyrics_file_for_track(&app, &track)
        .and_then(|lyrics_file| read_lyrics_file(lyrics_file, offset_seconds));

    if let Some(lyrics) = cached_lyrics.filter(|_| !replace_cached) {
        return Ok(AutoLyricsResult {
            status: "existing".to_owned(),
            lyrics: Some(lyrics),
            results: Vec::new(),
        });
    }

    let results = search_lrclib_lyrics_results(&track).await?;

    if results.is_empty() {
        return Ok(AutoLyricsResult {
            status: "not_found".to_owned(),
            lyrics: None,
            results,
        });
    }

    let selected_result = results
        .first()
        .cloned()
        .ok_or_else(|| "No usable LRCLIB lyrics were found.".to_owned())?;
    let lyrics = found_lyrics_from_result(&selected_result)
        .ok_or_else(|| "The best LRCLIB result does not include usable lyrics.".to_owned())?;
    let saved_lyrics = save_app_lyrics(
        &app,
        &track,
        lyrics,
        Some(&selected_result),
        true,
        offset_seconds,
    )?;

    Ok(AutoLyricsResult {
        status: "found".to_owned(),
        lyrics: Some(saved_lyrics),
        results: Vec::new(),
    })
}

#[tauri::command]
async fn search_track_lyrics_results(
    track_path: String,
    library: State<'_, Mutex<LibraryDatabase>>,
) -> Result<Vec<LrclibLyricsResult>, String> {
    let track = {
        let library = library
            .lock()
            .map_err(|_| "Library cache is unavailable.".to_owned())?;

        library
            .track_by_id(&track_path)?
            .ok_or_else(|| "Track is not in the library cache.".to_owned())?
    };

    search_lrclib_lyrics_results(&track).await
}

#[tauri::command]
fn save_track_lyrics_result(
    track_path: String,
    result: LrclibLyricsResult,
    replace_cached: bool,
    app: AppHandle,
    library: State<'_, Mutex<LibraryDatabase>>,
) -> Result<TrackLyrics, String> {
    let (track, offset_seconds) = {
        let library = library
            .lock()
            .map_err(|_| "Library cache is unavailable.".to_owned())?;

        let track = library
            .track_by_id(&track_path)?
            .ok_or_else(|| "Track is not in the library cache.".to_owned())?;
        let offset_seconds = library
            .lyrics_settings(&track_path)
            .unwrap_or_default()
            .offset_seconds;

        (track, offset_seconds)
    };
    let lyrics = found_lyrics_from_result(&result)
        .ok_or_else(|| "The selected LRCLIB result does not include usable lyrics.".to_owned())?;

    let saved_lyrics = save_app_lyrics(
        &app,
        &track,
        lyrics,
        Some(&result),
        replace_cached,
        offset_seconds,
    )?;
    let library = library
        .lock()
        .map_err(|_| "Library cache is unavailable.".to_owned())?;
    library.set_lyrics_preferred_source(&track.file_path, Some("cached_lrclib"))?;

    Ok(saved_lyrics)
}

#[tauri::command]
fn remove_cached_track_lyrics(
    track_path: String,
    app: AppHandle,
    library: State<'_, Mutex<LibraryDatabase>>,
) -> Result<(), String> {
    let lyrics_dir = app
        .path()
        .app_data_dir()
        .map_err(|error| format!("Could not resolve Cassette data folder: {error}"))?
        .join("lyrics");
    let cache_key = format!("{:016x}", stable_hash(&track_path));
    let paths = [
        lyrics_dir.join(format!("{cache_key}.lrc")),
        lyrics_dir.join(format!("{cache_key}.txt")),
        lyrics_dir.join(format!("{cache_key}.json")),
    ];

    for path in paths {
        if path.exists() {
            fs::remove_file(&path)
                .map_err(|error| format!("Could not remove cached lyrics: {error}"))?;
        }
    }

    let library = library
        .lock()
        .map_err(|_| "Library cache is unavailable.".to_owned())?;
    library.set_lyrics_preferred_source(&track_path, None)?;

    Ok(())
}

#[tauri::command]
fn set_track_lyrics_offset(
    track_path: String,
    offset_seconds: f64,
    library: State<'_, Mutex<LibraryDatabase>>,
) -> Result<f64, String> {
    let library = library
        .lock()
        .map_err(|_| "Library cache is unavailable.".to_owned())?;

    library
        .track_by_id(&track_path)?
        .ok_or_else(|| "Track is not in the library cache.".to_owned())?;
    library.set_lyrics_offset(&track_path, offset_seconds)
}

#[tauri::command]
async fn detect_audio_cd() -> Result<CdDetectResult, String> {
    #[cfg(target_os = "linux")]
    let detect = run_cdparanoia_query;
    #[cfg(target_os = "windows")]
    let detect = cd_windows::detect_audio_cd;

    #[cfg(any(target_os = "linux", target_os = "windows"))]
    {
        return tauri::async_runtime::spawn_blocking(detect)
            .await
            .map_err(|error| format!("Could not detect audio CD: {error}"))?;
    }

    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    Err("Audio CD detection and ripping are unavailable on this platform.".to_owned())
}

#[tauri::command]
async fn lookup_cd_metadata(
    expected_disc_key: Option<String>,
) -> Result<CdMetadataLookupResult, String> {
    #[cfg(any(target_os = "linux", target_os = "windows"))]
    {
        let disc_info = tauri::async_runtime::spawn_blocking(move || {
            #[cfg(target_os = "linux")]
            if expected_disc_key.is_some() {
                let detection = run_cdparanoia_query()?;
                verify_cd_identity(expected_disc_key.as_deref(), detection.disc_key.as_deref())?;
            }
            let disc = read_musicbrainz_disc()?;
            #[cfg(target_os = "windows")]
            verify_cd_identity(expected_disc_key.as_deref(), Some(&disc.id))?;
            Ok::<_, String>(disc)
        })
        .await
        .map_err(|error| format!("Could not read CD Disc ID: {error}"))??;

        return lookup_musicbrainz_disc(&disc_info).await;
    }

    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    {
        let _ = expected_disc_key;
        Err("Audio CD metadata lookup is unavailable on this platform.".to_owned())
    }
}

#[tauri::command]
async fn lookup_cd_cover(release_id: String) -> Result<CdCoverLookupResult, String> {
    lookup_cover_art_archive(&release_id).await
}

#[tauri::command]
async fn inspect_cover_image(path: String) -> Result<CdCoverLookupResult, String> {
    tauri::async_runtime::spawn_blocking(move || inspect_cover_image_blocking(path))
        .await
        .map_err(|error| format!("Could not inspect cover image: {error}"))?
}

#[tauri::command]
async fn rip_cd_to_flac(
    output_folder: String,
    metadata: Option<CdRipMetadata>,
    expected_disc_key: Option<String>,
    app: AppHandle,
) -> Result<CdRipResult, String> {
    #[cfg(any(target_os = "linux", target_os = "windows"))]
    {
        return tauri::async_runtime::spawn_blocking(move || {
            rip_cd_to_flac_blocking(output_folder, metadata, expected_disc_key, app)
        })
        .await
        .map_err(|error| format!("Could not rip audio CD: {error}"))?;
    }

    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    {
        let _ = (output_folder, metadata, expected_disc_key, app);
        Err("Audio CD detection and ripping are unavailable on this platform.".to_owned())
    }
}

#[derive(Debug)]
struct MusicBrainzDisc {
    id: String,
    toc: String,
}

#[cfg(target_os = "windows")]
fn read_musicbrainz_disc() -> Result<MusicBrainzDisc, String> {
    Ok(cd_windows::AudioDisc::detect()?.musicbrainz_disc())
}

#[cfg(target_os = "linux")]
fn read_musicbrainz_disc() -> Result<MusicBrainzDisc, String> {
    unsafe {
        let library = load_libdiscid()?;
        let discid_new = library
            .get::<unsafe extern "C" fn() -> *mut c_void>(b"discid_new\0")
            .map_err(|error| format!("Installed libdiscid is missing discid_new: {error}"))?;
        let discid_free = library
            .get::<unsafe extern "C" fn(*mut c_void)>(b"discid_free\0")
            .map_err(|error| format!("Installed libdiscid is missing discid_free: {error}"))?;
        let discid_read_sparse = library
            .get::<unsafe extern "C" fn(*mut c_void, *const c_char, c_uint) -> c_int>(
                b"discid_read_sparse\0",
            )
            .map_err(|error| {
                format!("Installed libdiscid is missing discid_read_sparse: {error}")
            })?;
        let discid_get_id = library
            .get::<unsafe extern "C" fn(*mut c_void) -> *const c_char>(b"discid_get_id\0")
            .map_err(|error| format!("Installed libdiscid is missing discid_get_id: {error}"))?;
        let discid_get_toc_string = library
            .get::<unsafe extern "C" fn(*mut c_void) -> *const c_char>(b"discid_get_toc_string\0")
            .map_err(|error| {
                format!("Installed libdiscid is missing discid_get_toc_string: {error}")
            })?;
        let discid_get_error_msg = library
            .get::<unsafe extern "C" fn(*mut c_void) -> *const c_char>(b"discid_get_error_msg\0")
            .map_err(|error| {
                format!("Installed libdiscid is missing discid_get_error_msg: {error}")
            })?;
        let disc = discid_new();

        if disc.is_null() {
            return Err("libdiscid could not allocate a Disc ID reader.".to_owned());
        }

        let read_feature = 1;
        let read_result = discid_read_sparse(disc, std::ptr::null(), read_feature);
        if read_result != 1 {
            let error = c_string_from_ptr(discid_get_error_msg(disc))
                .unwrap_or_else(|| "Could not read the audio CD TOC.".to_owned());
            discid_free(disc);
            return Err(format!("Could not read Disc ID with libdiscid: {error}"));
        }

        let id = c_string_from_ptr(discid_get_id(disc))
            .filter(|value| !value.is_empty())
            .ok_or_else(|| "libdiscid returned an empty Disc ID.".to_owned())?;
        let toc = c_string_from_ptr(discid_get_toc_string(disc)).unwrap_or_default();
        discid_free(disc);

        Ok(MusicBrainzDisc { id, toc })
    }
}

#[cfg(target_os = "linux")]
fn load_libdiscid() -> Result<Library, String> {
    for name in ["libdiscid.so.0", "libdiscid.so"] {
        if let Ok(library) = unsafe { Library::new(name) } {
            return Ok(library);
        }
    }

    Err("libdiscid is not installed. Install libdiscid and try metadata lookup again.".to_owned())
}

#[cfg(target_os = "linux")]
unsafe fn c_string_from_ptr(value: *const c_char) -> Option<String> {
    if value.is_null() {
        return None;
    }

    CStr::from_ptr(value).to_str().ok().map(str::to_owned)
}

async fn lookup_musicbrainz_disc(disc: &MusicBrainzDisc) -> Result<CdMetadataLookupResult, String> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(20))
        .user_agent(MUSICBRAINZ_USER_AGENT)
        .build()
        .map_err(|error| format!("Could not prepare MusicBrainz lookup: {error}"))?;
    let url = format!(
        "https://musicbrainz.org/ws/2/discid/{}?fmt=json&inc=artists+recordings+release-groups+labels",
        disc.id
    );
    let response = client
        .get(url)
        .send()
        .await
        .map_err(|error| format!("MusicBrainz is unavailable or offline: {error}"))?;

    if response.status() == reqwest::StatusCode::NOT_FOUND {
        return Ok(CdMetadataLookupResult {
            disc_id: disc.id.clone(),
            toc: disc.toc.clone(),
            releases: Vec::new(),
            error: Some("No matching MusicBrainz release was found for this Disc ID.".to_owned()),
        });
    }

    if !response.status().is_success() {
        return Err(format!(
            "MusicBrainz lookup failed with HTTP status {}.",
            response.status()
        ));
    }

    let payload = response
        .json::<serde_json::Value>()
        .await
        .map_err(|error| format!("Could not read MusicBrainz metadata: {error}"))?;
    let mut releases = payload
        .get("releases")
        .and_then(serde_json::Value::as_array)
        .map(|values| {
            values
                .iter()
                .filter_map(|release| musicbrainz_release_from_json(release, &disc.id))
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    releases.sort_by(|left, right| {
        right
            .track_count
            .cmp(&left.track_count)
            .then_with(|| left.title.cmp(&right.title))
            .then_with(|| left.artist.cmp(&right.artist))
    });
    let error = if releases.is_empty() {
        Some("No matching MusicBrainz release was found for this Disc ID.".to_owned())
    } else {
        None
    };

    Ok(CdMetadataLookupResult {
        disc_id: disc.id.clone(),
        toc: disc.toc.clone(),
        releases,
        error,
    })
}

fn musicbrainz_release_from_json(
    release: &serde_json::Value,
    disc_id: &str,
) -> Option<CdMetadataRelease> {
    let id = json_string(release.get("id"))?;
    let title = json_string(release.get("title")).unwrap_or_else(|| "Unknown Album".to_owned());
    let artist = musicbrainz_artist_credit(release)
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| "Unknown Artist".to_owned());
    let date = json_string(release.get("date"));
    let year = date
        .as_deref()
        .and_then(|value| value.get(0..4))
        .filter(|value| value.chars().all(|character| character.is_ascii_digit()))
        .map(str::to_owned);
    let country = json_string(release.get("country"));
    let (format, disc_number, tracks) = musicbrainz_medium_for_disc(release, disc_id);
    let track_count = tracks.len() as u32;
    let (label, catalog_number) = musicbrainz_label_info(release);

    Some(CdMetadataRelease {
        id,
        title,
        artist,
        date,
        year,
        country,
        format,
        label,
        catalog_number,
        track_count,
        disc_number,
        tracks,
    })
}

fn musicbrainz_medium_for_disc(
    release: &serde_json::Value,
    disc_id: &str,
) -> (Option<String>, Option<u32>, Vec<CdRipMetadataTrack>) {
    let media = release
        .get("media")
        .and_then(serde_json::Value::as_array)
        .cloned()
        .unwrap_or_default();
    let selected_medium = media
        .iter()
        .find(|medium| medium_has_disc_id(medium, disc_id))
        .or_else(|| media.first());

    let Some(medium) = selected_medium else {
        return (None, None, Vec::new());
    };

    let format = json_string(medium.get("format"));
    let disc_number = medium
        .get("position")
        .and_then(serde_json::Value::as_u64)
        .and_then(|value| u32::try_from(value).ok());
    let tracks = medium
        .get("tracks")
        .and_then(serde_json::Value::as_array)
        .map(|tracks| {
            tracks
                .iter()
                .enumerate()
                .map(|(index, track)| {
                    let number = track
                        .get("number")
                        .and_then(serde_json::Value::as_str)
                        .and_then(|value| value.parse::<u32>().ok())
                        .or_else(|| {
                            track
                                .get("position")
                                .and_then(serde_json::Value::as_u64)
                                .and_then(|value| u32::try_from(value).ok())
                        })
                        .unwrap_or((index + 1) as u32);
                    let title = json_string(track.get("title"))
                        .or_else(|| {
                            track
                                .get("recording")
                                .and_then(|recording| json_string(recording.get("title")))
                        })
                        .unwrap_or_else(|| format!("Track {number:02}"));
                    let artist = musicbrainz_artist_credit(track)
                        .or_else(|| track.get("recording").and_then(musicbrainz_artist_credit))
                        .unwrap_or_default();

                    CdRipMetadataTrack {
                        number,
                        title,
                        artist,
                        disc_number,
                    }
                })
                .collect()
        })
        .unwrap_or_default();

    (format, disc_number, tracks)
}

fn medium_has_disc_id(medium: &serde_json::Value, disc_id: &str) -> bool {
    medium
        .get("discs")
        .and_then(serde_json::Value::as_array)
        .map(|discs| {
            discs
                .iter()
                .any(|disc| disc.get("id").and_then(serde_json::Value::as_str) == Some(disc_id))
        })
        .unwrap_or(false)
}

fn musicbrainz_artist_credit(value: &serde_json::Value) -> Option<String> {
    let artists = value.get("artist-credit")?.as_array()?;
    let mut name = String::new();

    for artist_credit in artists {
        if let Some(part) = json_string(artist_credit.get("name")).or_else(|| {
            artist_credit
                .get("artist")
                .and_then(|artist| json_string(artist.get("name")))
        }) {
            name.push_str(&part);
        }

        if let Some(joinphrase) = artist_credit
            .get("joinphrase")
            .and_then(serde_json::Value::as_str)
        {
            name.push_str(joinphrase);
        }
    }

    let trimmed = name.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

fn musicbrainz_label_info(release: &serde_json::Value) -> (Option<String>, Option<String>) {
    let Some(label_info) = release
        .get("label-info")
        .and_then(serde_json::Value::as_array)
        .and_then(|labels| labels.first())
    else {
        return (None, None);
    };
    let label = label_info
        .get("label")
        .and_then(|label| json_string(label.get("name")));
    let catalog_number = json_string(label_info.get("catalog-number"));

    (label, catalog_number)
}

fn json_string(value: Option<&serde_json::Value>) -> Option<String> {
    value
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

async fn lookup_cover_art_archive(release_id: &str) -> Result<CdCoverLookupResult, String> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(20))
        .user_agent(MUSICBRAINZ_USER_AGENT)
        .build()
        .map_err(|error| format!("Could not prepare cover lookup: {error}"))?;
    let url = format!("https://coverartarchive.org/release/{release_id}/");
    let response = client
        .get(url)
        .header(reqwest::header::ACCEPT, "application/json")
        .send()
        .await
        .map_err(|error| format!("Cover lookup failed: {error}"))?;

    if response.status() == reqwest::StatusCode::NOT_FOUND {
        return Ok(CdCoverLookupResult {
            found: false,
            cover: None,
            message: Some("No cover art found".to_owned()),
        });
    }

    if !response.status().is_success() {
        return Err(format!(
            "Cover lookup failed with HTTP status {}.",
            response.status()
        ));
    }

    let payload = response
        .json::<serde_json::Value>()
        .await
        .map_err(|error| format!("Could not read cover metadata: {error}"))?;
    let Some(image_url) = cover_art_archive_front_image_url(&payload) else {
        return Ok(CdCoverLookupResult {
            found: false,
            cover: None,
            message: Some("No cover art found".to_owned()),
        });
    };

    let image_response = client
        .get(&image_url)
        .send()
        .await
        .map_err(|error| format!("Could not download cover art: {error}"))?;

    if !image_response.status().is_success() {
        return Err(format!(
            "Cover image download failed with HTTP status {}.",
            image_response.status()
        ));
    }

    let content_type = image_response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned);
    let bytes = image_response
        .bytes()
        .await
        .map_err(|error| format!("Could not read cover image: {error}"))?
        .to_vec();
    let (mime_type, extension) = cover_mime_and_extension(&bytes, content_type.as_deref())
        .ok_or_else(|| "Cover Art Archive returned an unsupported image type.".to_owned())?;
    let cover_path = save_temp_cd_cover(release_id, &extension, &bytes)?;

    Ok(CdCoverLookupResult {
        found: true,
        cover: Some(CdRipCover {
            source: "cover-art-archive".to_owned(),
            path: cover_path.to_string_lossy().to_string(),
            mime_type,
            extension,
        }),
        message: Some("Cover found".to_owned()),
    })
}

fn cover_art_archive_front_image_url(payload: &serde_json::Value) -> Option<String> {
    let images = payload.get("images")?.as_array()?;
    let selected = images
        .iter()
        .find(|image| image.get("front").and_then(serde_json::Value::as_bool) == Some(true))
        .or_else(|| {
            images.iter().find(|image| {
                image
                    .get("types")
                    .and_then(serde_json::Value::as_array)
                    .map(|types| {
                        types.iter().any(|value| {
                            value
                                .as_str()
                                .map(|value| value.eq_ignore_ascii_case("front"))
                                .unwrap_or(false)
                        })
                    })
                    .unwrap_or(false)
            })
        })?;

    json_string(selected.get("image"))
}

fn save_temp_cd_cover(release_id: &str, extension: &str, data: &[u8]) -> Result<PathBuf, String> {
    let directory = std::env::temp_dir().join("cassette-cd-covers");
    fs::create_dir_all(&directory)
        .map_err(|error| format!("Could not create temporary cover folder: {error}"))?;
    let path = directory.join(format!(
        "{:016x}-{}.{}",
        stable_hash(release_id),
        unique_timestamp_nanos(),
        extension
    ));
    fs::write(&path, data).map_err(|error| format!("Could not cache cover image: {error}"))?;

    Ok(path)
}

fn inspect_cover_image_blocking(path: String) -> Result<CdCoverLookupResult, String> {
    let path = PathBuf::from(path);
    if !path.exists() {
        return Err("Selected cover image does not exist.".to_owned());
    }
    if !path.is_file() {
        return Err("Selected cover image is not a file.".to_owned());
    }

    let data = fs::read(&path).map_err(|error| format!("Could not read cover image: {error}"))?;
    let (mime_type, extension) = cover_mime_and_extension(&data, None)
        .ok_or_else(|| "Selected cover image must be JPG, PNG, or WEBP.".to_owned())?;

    Ok(CdCoverLookupResult {
        found: true,
        cover: Some(CdRipCover {
            source: "manual".to_owned(),
            path: path.to_string_lossy().to_string(),
            mime_type,
            extension,
        }),
        message: Some("Manual cover selected".to_owned()),
    })
}

fn cover_mime_and_extension(data: &[u8], content_type: Option<&str>) -> Option<(String, String)> {
    if data.starts_with(&[0xff, 0xd8, 0xff]) {
        return Some(("image/jpeg".to_owned(), "jpg".to_owned()));
    }

    if data.starts_with(&[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a]) {
        return Some(("image/png".to_owned(), "png".to_owned()));
    }

    if data.len() >= 12 && data.starts_with(b"RIFF") && &data[8..12] == b"WEBP" {
        return Some(("image/webp".to_owned(), "webp".to_owned()));
    }

    match content_type?.to_ascii_lowercase().as_str() {
        "image/jpeg" | "image/jpg" => Some(("image/jpeg".to_owned(), "jpg".to_owned())),
        "image/png" => Some(("image/png".to_owned(), "png".to_owned())),
        "image/webp" => Some(("image/webp".to_owned(), "webp".to_owned())),
        _ => None,
    }
}

#[cfg(target_os = "linux")]
fn run_cdparanoia_query() -> Result<CdDetectResult, String> {
    let output = match Command::new("cdparanoia").arg("-Q").output() {
        Ok(output) => output,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(CdDetectResult {
                drive_found: false,
                disc_found: false,
                disc_key: None,
                tracks: Vec::new(),
                raw_output: String::new(),
                error: Some(
                    "cdparanoia is not installed. Install cdparanoia and try again.".to_owned(),
                ),
            });
        }
        Err(error) => {
            return Ok(CdDetectResult {
                drive_found: false,
                disc_found: false,
                disc_key: None,
                tracks: Vec::new(),
                raw_output: String::new(),
                error: Some(format!("Could not run cdparanoia: {error}")),
            });
        }
    };

    Ok(parse_cdparanoia_query_output(output))
}

fn parse_cdparanoia_query_output(output: Output) -> CdDetectResult {
    let raw_output = command_output_text(&output);
    let tracks = parse_cdparanoia_tracks(&raw_output);
    let lower_output = raw_output.to_lowercase();
    let drive_found = !lower_output.contains("unable to open cdrom")
        && !lower_output.contains("could not open")
        && !lower_output.contains("no cdrom")
        && !lower_output.contains("no such file or directory");
    let disc_found = !tracks.is_empty();
    let disc_key = disc_found.then(|| {
        let toc = raw_output
            .lines()
            .filter(|line| parse_cdparanoia_track_line(line).is_some())
            .flat_map(str::split_whitespace)
            .collect::<Vec<_>>()
            .join(" ");
        format!("{:016x}", stable_hash(&toc))
    });
    let error = if disc_found {
        None
    } else {
        cdparanoia_query_error(&lower_output)
    };

    CdDetectResult {
        drive_found,
        disc_found,
        disc_key,
        tracks,
        raw_output,
        error,
    }
}

fn parse_cdparanoia_tracks(raw_output: &str) -> Vec<CdRipTrack> {
    raw_output
        .lines()
        .filter_map(parse_cdparanoia_track_line)
        .collect()
}

fn parse_cdparanoia_track_line(line: &str) -> Option<CdRipTrack> {
    let trimmed = line.trim_start();
    let first_token = trimmed.split_whitespace().next()?;
    let number = first_token.strip_suffix('.')?.parse::<u32>().ok()?;
    let duration = trimmed
        .find('[')
        .and_then(|start| {
            trimmed[start + 1..]
                .find(']')
                .map(|end| trimmed[start + 1..start + 1 + end].to_owned())
        })
        .filter(|value| !value.trim().is_empty());
    let duration_seconds = duration.as_deref().and_then(cd_duration_to_seconds);

    Some(CdRipTrack {
        number,
        duration,
        duration_seconds,
        status: Some("pending".to_owned()),
        output_filename: Some(cd_track_filename(number)),
        error: None,
        warning: None,
    })
}

fn cd_duration_to_seconds(value: &str) -> Option<u32> {
    let mut parts = value.split([':', '.']);
    let minutes = parts.next()?.parse::<u32>().ok()?;
    let seconds = parts.next()?.parse::<u32>().ok()?;

    Some(minutes.saturating_mul(60).saturating_add(seconds))
}

fn cdparanoia_query_error(lower_output: &str) -> Option<String> {
    if lower_output.contains("unable to open cdrom")
        || lower_output.contains("could not open")
        || lower_output.contains("no cdrom")
        || lower_output.contains("no such file or directory")
    {
        return Some("No CD drive was found or the drive could not be opened.".to_owned());
    }

    if lower_output.contains("no audio")
        || lower_output.contains("no table of contents")
        || lower_output.contains("no medium")
        || lower_output.contains("no disc")
        || lower_output.contains("not contain")
    {
        return Some("No audio CD was detected in the drive.".to_owned());
    }

    Some("No audio CD tracks were found. Insert an audio CD and try again.".to_owned())
}

#[cfg(any(target_os = "linux", target_os = "windows"))]
fn rip_cd_to_flac_blocking(
    output_folder: String,
    metadata: Option<CdRipMetadata>,
    expected_disc_key: Option<String>,
    app: AppHandle,
) -> Result<CdRipResult, String> {
    let output_root = PathBuf::from(output_folder);
    if !output_root.exists() {
        return Err("Selected output folder does not exist.".to_owned());
    }
    if !output_root.is_dir() {
        return Err("Selected output path is not a folder.".to_owned());
    }

    #[cfg(target_os = "windows")]
    let disc = cd_windows::AudioDisc::detect()?;
    #[cfg(target_os = "windows")]
    verify_cd_identity(
        expected_disc_key.as_deref(),
        Some(&disc.musicbrainz_disc().id),
    )?;
    #[cfg(target_os = "windows")]
    let tracks = disc.rip_tracks();
    #[cfg(target_os = "windows")]
    let encode_track =
        |number, wav_path: &Path, flac_path: &Path| disc.rip_track(number, wav_path, flac_path);

    #[cfg(target_os = "linux")]
    let tracks = {
        ensure_command_available(
            "cdparanoia",
            "cdparanoia is not installed. Install cdparanoia and try again.",
        )?;
        ensure_command_available("flac", "flac is not installed. Install flac and try again.")?;

        let detection = run_cdparanoia_query()?;
        verify_cd_identity(expected_disc_key.as_deref(), detection.disc_key.as_deref())?;
        if !detection.drive_found || !detection.disc_found {
            return Err(detection
                .error
                .unwrap_or_else(|| "No audio CD was detected in the drive.".to_owned()));
        }
        detection.tracks
    };
    #[cfg(target_os = "linux")]
    let encode_track = rip_track_with_system_tools;

    let metadata = metadata.unwrap_or_default();
    let (rip_folder_name, folder_warning) = cd_rip_folder_name(Some(&metadata));
    let rip_folder = create_cd_rip_folder(&output_root, &rip_folder_name)?;
    let rip_folder_string = rip_folder.to_string_lossy().to_string();
    let (prepared_cover, cover_warning) = prepare_cd_cover(Some(&metadata), &rip_folder);

    emit_cd_rip_event(
        &app,
        "cd-rip-started",
        CdRipEvent {
            output_folder: Some(rip_folder_string.clone()),
            track_number: None,
            output_filename: None,
            output_path: None,
            message: Some("CD rip started.".to_owned()),
        },
    );

    let track_total = tracks.len() as u32;
    let mut ripped_tracks = Vec::with_capacity(tracks.len());

    for detected_track in tracks {
        let fallback_track = CdRipMetadataTrack {
            number: detected_track.number,
            title: String::new(),
            artist: String::new(),
            disc_number: None,
        };
        let metadata_track = metadata
            .tracks
            .iter()
            .find(|track| track.number == detected_track.number)
            .unwrap_or(&fallback_track);
        let (output_filename, filename_warning) =
            cd_track_filename_from_metadata(detected_track.number, Some(metadata_track));
        let output_path = rip_folder.join(&output_filename);
        let wav_path = rip_folder.join(format!(".track-{:02}.wav", detected_track.number));
        let staged_flac = wav_path.with_extension("flac.part");
        let output_path_string = output_path.to_string_lossy().to_string();

        emit_cd_rip_event(
            &app,
            "cd-rip-track-started",
            CdRipEvent {
                output_folder: Some(rip_folder_string.clone()),
                track_number: Some(detected_track.number),
                output_filename: Some(output_filename.clone()),
                output_path: Some(output_path_string.clone()),
                message: Some(format!("Ripping track {:02}.", detected_track.number)),
            },
        );

        let mut track_result = detected_track.clone();
        track_result.status = Some("ripping".to_owned());
        track_result.output_filename = Some(output_filename.clone());
        track_result.warning = merge_warnings(
            merge_warnings(folder_warning.clone(), filename_warning),
            cover_warning.clone(),
        );

        let result = encode_track(detected_track.number, &wav_path, &staged_flac).and_then(|()| {
            fs::rename(&staged_flac, &output_path)
                .map_err(|error| format!("Could not save the encoded track: {error}"))
        });
        let _ = fs::remove_file(&wav_path);
        if result.is_err() {
            let _ = fs::remove_file(&staged_flac);
        }
        let result = result.map(|()| {
            write_flac_tags(
                &output_path,
                &metadata,
                metadata_track,
                track_total,
                prepared_cover.as_ref(),
            )
            .err()
            .map(|error| format!("Rip succeeded, but metadata tags could not be written: {error}"))
        });
        match result {
            Ok(tag_warning) => {
                track_result.status = Some("done".to_owned());
                track_result.error = None;
                if let Some(tag_warning) = tag_warning {
                    track_result.warning = merge_warnings(track_result.warning, Some(tag_warning));
                }
                emit_cd_rip_event(
                    &app,
                    "cd-rip-track-finished",
                    CdRipEvent {
                        output_folder: Some(rip_folder_string.clone()),
                        track_number: Some(detected_track.number),
                        output_filename: Some(output_filename),
                        output_path: Some(output_path_string),
                        message: Some(format!("Track {:02} finished.", detected_track.number)),
                    },
                );
            }
            Err(error) => {
                track_result.status = Some("error".to_owned());
                track_result.error = Some(error.clone());
                emit_cd_rip_event(
                    &app,
                    "cd-rip-track-error",
                    CdRipEvent {
                        output_folder: Some(rip_folder_string.clone()),
                        track_number: Some(detected_track.number),
                        output_filename: Some(output_filename),
                        output_path: Some(output_path_string),
                        message: Some(error),
                    },
                );
            }
        }

        ripped_tracks.push(track_result);
    }

    emit_cd_rip_event(
        &app,
        "cd-rip-finished",
        CdRipEvent {
            output_folder: Some(rip_folder_string.clone()),
            track_number: None,
            output_filename: None,
            output_path: None,
            message: Some("CD rip finished.".to_owned()),
        },
    );

    Ok(CdRipResult {
        output_folder: rip_folder_string,
        tracks: ripped_tracks,
    })
}

#[cfg(any(target_os = "linux", target_os = "windows"))]
fn verify_cd_identity(expected: Option<&str>, actual: Option<&str>) -> Result<(), String> {
    if expected.is_some() && expected != actual {
        return Err("The audio CD changed. Detect the current disc before continuing.".to_owned());
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn rip_track_with_system_tools(
    track_number: u32,
    wav_path: &Path,
    flac_path: &Path,
) -> Result<(), String> {
    let rip_output = Command::new("cdparanoia")
        .arg(track_number.to_string())
        .arg(wav_path)
        .output()
        .map_err(|error| format!("Could not rip track {track_number:02}: {error}"))?;

    if !rip_output.status.success() {
        return Err(format!(
            "Track {track_number:02} rip failed: {}",
            short_command_error(&rip_output)
        ));
    }

    let flac_output = Command::new("flac")
        .arg("-f")
        .arg("-o")
        .arg(flac_path)
        .arg(wav_path)
        .output()
        .map_err(|error| format!("Could not encode track {track_number:02} to FLAC: {error}"))?;

    if !flac_output.status.success() {
        return Err(format!(
            "Track {track_number:02} FLAC encoding failed: {}",
            short_command_error(&flac_output)
        ));
    }

    Ok(())
}

#[cfg(target_os = "linux")]
fn ensure_command_available(command: &str, missing_message: &str) -> Result<(), String> {
    match Command::new(command).arg("--version").output() {
        Ok(_) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Err(missing_message.to_owned()),
        Err(error) => Err(format!("Could not run {command}: {error}")),
    }
}

fn command_output_text(output: &Output) -> String {
    let mut text = String::new();
    text.push_str(&String::from_utf8_lossy(&output.stdout));
    text.push_str(&String::from_utf8_lossy(&output.stderr));
    text
}

fn short_command_error(output: &Output) -> String {
    let text = command_output_text(output);
    text.lines()
        .rev()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("system command failed")
        .to_owned()
}

#[cfg(target_os = "linux")]
fn detect_dvd_blocking() -> DvdDetectResult {
    for device_path in ["/dev/dvd", "/dev/sr0", "/dev/cdrom"] {
        let path = Path::new(device_path);

        if !path.exists() {
            continue;
        }

        return DvdDetectResult {
            found: true,
            device_path: Some(device_path.to_owned()),
            readable: fs::File::open(path).is_ok(),
            error: None,
        };
    }

    DvdDetectResult {
        found: false,
        device_path: None,
        readable: false,
        error: Some("No DVD drive was found at /dev/dvd, /dev/sr0, or /dev/cdrom.".to_owned()),
    }
}

#[cfg(target_os = "linux")]
fn scan_dvd_titles_blocking(source: String) -> Result<DvdTitleScanResult, String> {
    ensure_command_available(
        "lsdvd",
        "lsdvd is not installed. Install lsdvd to scan readable DVD titles.",
    )?;
    let source_path = PathBuf::from(source);
    let source_type = dvd_source_type(&source_path)?;
    let output = Command::new("lsdvd")
        .arg(&source_path)
        .output()
        .map_err(|error| format!("Could not run lsdvd: {error}"))?;
    let raw_output = command_output_text(&output);

    if !output.status.success() {
        return Ok(DvdTitleScanResult {
            source_type,
            source_path: source_path.to_string_lossy().into_owned(),
            titles: Vec::new(),
            raw_output: Some(raw_output.clone()),
            error: Some(dvd_tool_error(
                &raw_output,
                "Could not scan DVD titles with lsdvd.",
            )),
        });
    }

    let mut titles = parse_lsdvd_titles(&raw_output);
    mark_likely_main_title(&mut titles);
    let error = titles.is_empty().then(|| {
        "No DVD titles were found. The source may not be a readable video DVD.".to_owned()
    });

    Ok(DvdTitleScanResult {
        source_type,
        source_path: source_path.to_string_lossy().into_owned(),
        titles,
        raw_output: Some(raw_output),
        error,
    })
}

#[cfg(target_os = "linux")]
fn import_dvd_title_blocking(
    source: String,
    title_number: u32,
    output_folder: String,
    metadata: DvdImportMetadata,
    app: AppHandle,
) -> Result<ImportedDvdVideo, String> {
    ensure_command_available(
        "ffmpeg",
        "ffmpeg is not installed. Install ffmpeg to import readable DVD titles.",
    )?;

    if title_number == 0 {
        return Err("Choose a DVD title before importing.".to_owned());
    }

    let source_path = PathBuf::from(source);
    let _source_type = dvd_source_type(&source_path)?;
    let output_root = PathBuf::from(output_folder);

    if !output_root.exists() {
        return Err("Selected DVD import output folder does not exist.".to_owned());
    }

    if !output_root.is_dir() {
        return Err("Selected DVD import output path is not a folder.".to_owned());
    }

    let title =
        clean_text(Some(metadata.title)).unwrap_or_else(|| format!("DVD Title {title_number:02}"));
    let artist = clean_text(Some(metadata.artist)).unwrap_or_else(|| "Unknown Artist".to_owned());
    let video_type = normalize_video_type(&metadata.video_type);
    let fallback_folder = format!("DVD Import {}", rip_folder_timestamp());
    let raw_folder = metadata
        .year
        .map(|year| format!("{artist} - {title} ({year})"))
        .unwrap_or_else(|| format!("{artist} - {title}"));
    let (folder_name, _) = sanitize_path_component(&raw_folder, &fallback_folder);
    let import_folder = unique_child_folder(&output_root, &folder_name);
    fs::create_dir_all(&import_folder)
        .map_err(|error| format!("Could not create DVD import folder: {error}"))?;

    let fallback_filename = format!("DVD Import {}.mkv", rip_folder_timestamp());
    let output_stem = metadata
        .output_filename
        .as_deref()
        .and_then(|value| clean_text(Some(value.to_owned())))
        .unwrap_or_else(|| raw_folder.clone());
    let (mut output_filename, _) = sanitize_path_component(&output_stem, &fallback_filename);

    if !output_filename.to_lowercase().ends_with(".mkv") {
        output_filename.push_str(".mkv");
    }

    let output_path = import_folder.join(output_filename);
    let _ = app.emit(
        "dvd-import-started",
        DvdImportEvent {
            output_folder: Some(import_folder.to_string_lossy().into_owned()),
            output_path: Some(output_path.to_string_lossy().into_owned()),
            title_number: Some(title_number),
            message: Some("DVD import started.".to_owned()),
        },
    );
    let _ = app.emit(
        "dvd-import-title-started",
        DvdImportEvent {
            output_folder: Some(import_folder.to_string_lossy().into_owned()),
            output_path: Some(output_path.to_string_lossy().into_owned()),
            title_number: Some(title_number),
            message: Some(format!("Importing DVD title {title_number:02}.")),
        },
    );

    let copy_result = run_dvd_ffmpeg_import(&source_path, title_number, &output_path, true);

    if let Err(copy_error) = copy_result {
        let _ = app.emit(
            "dvd-import-progress",
            DvdImportEvent {
                output_folder: Some(import_folder.to_string_lossy().into_owned()),
                output_path: Some(output_path.to_string_lossy().into_owned()),
                title_number: Some(title_number),
                message: Some("Stream copy failed; retrying with an encode fallback.".to_owned()),
            },
        );

        if is_dvd_unsupported_error(&copy_error) {
            let message = dvd_tool_error(&copy_error, "DVD import failed.");
            let _ = app.emit(
                "dvd-import-error",
                DvdImportEvent {
                    output_folder: Some(import_folder.to_string_lossy().into_owned()),
                    output_path: Some(output_path.to_string_lossy().into_owned()),
                    title_number: Some(title_number),
                    message: Some(message.clone()),
                },
            );
            return Err(message);
        }

        if let Err(encode_error) =
            run_dvd_ffmpeg_import(&source_path, title_number, &output_path, false)
        {
            let message = dvd_tool_error(&encode_error, "DVD import failed.");
            let _ = app.emit(
                "dvd-import-error",
                DvdImportEvent {
                    output_folder: Some(import_folder.to_string_lossy().into_owned()),
                    output_path: Some(output_path.to_string_lossy().into_owned()),
                    title_number: Some(title_number),
                    message: Some(message.clone()),
                },
            );
            return Err(message);
        }
    }

    let duration_seconds = ffprobe_video_duration_seconds(&output_path);
    let thumbnail_path = app
        .path()
        .app_data_dir()
        .ok()
        .map(|path| path.join("video-thumbnails"))
        .and_then(|thumbnail_dir| {
            generate_video_thumbnail(&output_path, duration_seconds, &thumbnail_dir)
        });
    let now = unix_timestamp();
    let file_name = output_path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "dvd-import.mkv".to_owned());
    let video = VideoEntry {
        id: output_path.to_string_lossy().into_owned(),
        file_path: output_path.to_string_lossy().into_owned(),
        file_name,
        title,
        artist: Some(artist),
        video_type,
        source: normalize_video_source("dvd_import"),
        release_or_collection: clean_text(metadata.release_or_collection),
        year: metadata.year,
        venue: clean_text(metadata.venue),
        city: clean_text(metadata.city),
        country: clean_text(metadata.country),
        description_or_notes: clean_text(metadata.description_or_notes),
        duration_seconds,
        thumbnail_path,
        last_position_seconds: 0,
        play_count: 0,
        last_played_at: None,
        created_at: now,
        updated_at: now,
    };

    let _ = app.emit(
        "dvd-import-finished",
        DvdImportEvent {
            output_folder: Some(import_folder.to_string_lossy().into_owned()),
            output_path: Some(output_path.to_string_lossy().into_owned()),
            title_number: Some(title_number),
            message: Some("DVD import complete.".to_owned()),
        },
    );

    Ok(ImportedDvdVideo {
        video,
        output_folder: import_folder.to_string_lossy().into_owned(),
        output_path: output_path.to_string_lossy().into_owned(),
    })
}

#[cfg(target_os = "linux")]
fn run_dvd_ffmpeg_import(
    source_path: &Path,
    title_number: u32,
    output_path: &Path,
    stream_copy: bool,
) -> Result<(), String> {
    let mut command = Command::new("ffmpeg");
    command
        .args([
            "-y",
            "-hide_banner",
            "-loglevel",
            "info",
            "-f",
            "dvdvideo",
            "-title",
        ])
        .arg(title_number.to_string())
        .arg("-i")
        .arg(source_path)
        .args(["-map", "0"]);

    if stream_copy {
        command.args(["-c", "copy"]);
    } else {
        command.args([
            "-c:v", "libx264", "-preset", "veryfast", "-crf", "18", "-c:a", "aac", "-b:a", "192k",
        ]);
    }

    let output = command
        .arg(output_path)
        .output()
        .map_err(|error| format!("Could not run ffmpeg: {error}"))?;

    if output.status.success() {
        Ok(())
    } else {
        Err(command_output_text(&output))
    }
}

fn dvd_source_type(path: &Path) -> Result<String, String> {
    if path.is_dir() {
        if is_video_ts_folder(path) {
            return Ok("video_ts_folder".to_owned());
        }

        return Err("Selected folder is not a VIDEO_TS folder.".to_owned());
    }

    if path.exists() {
        return Ok("physical_device".to_owned());
    }

    Err("DVD source does not exist.".to_owned())
}

fn is_video_ts_folder(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .map(|name| name.eq_ignore_ascii_case("VIDEO_TS"))
        .unwrap_or(false)
        && path.join("VIDEO_TS.IFO").exists()
}

fn parse_lsdvd_titles(raw_output: &str) -> Vec<DvdTitle> {
    let mut titles = Vec::new();

    for line in raw_output.lines().map(str::trim) {
        if !line.starts_with("Title:") {
            continue;
        }

        let Some(number) = parse_lsdvd_title_number(line) else {
            continue;
        };
        let duration = parse_lsdvd_field(line, "Length:");
        let duration_seconds = duration.as_deref().and_then(parse_dvd_duration_seconds);
        let chapters =
            parse_lsdvd_field(line, "Chapters:").and_then(|value| value.parse::<u32>().ok());

        titles.push(DvdTitle {
            number,
            duration,
            duration_seconds,
            chapters,
            likely_main_title: false,
        });
    }

    titles
}

fn parse_lsdvd_title_number(line: &str) -> Option<u32> {
    let value = line.strip_prefix("Title:")?.trim();
    let number = value
        .split([',', ' '])
        .find(|part| !part.trim().is_empty())?
        .trim()
        .trim_start_matches('0');

    if number.is_empty() {
        Some(0)
    } else {
        number.parse::<u32>().ok()
    }
}

fn parse_lsdvd_field(line: &str, key: &str) -> Option<String> {
    let start = line.find(key)? + key.len();
    let value = line[start..]
        .split(',')
        .next()
        .map(str::trim)
        .filter(|value| !value.is_empty())?;

    Some(value.to_owned())
}

fn parse_dvd_duration_seconds(value: &str) -> Option<u32> {
    let time = value.split('.').next().unwrap_or(value);
    let parts = time
        .split(':')
        .filter_map(|part| part.parse::<u32>().ok())
        .collect::<Vec<_>>();

    match parts.as_slice() {
        [hours, minutes, seconds] => Some(hours * 3600 + minutes * 60 + seconds),
        [minutes, seconds] => Some(minutes * 60 + seconds),
        [seconds] => Some(*seconds),
        _ => None,
    }
}

fn mark_likely_main_title(titles: &mut [DvdTitle]) {
    let Some((index, _)) = titles
        .iter()
        .enumerate()
        .max_by_key(|(_, title)| title.duration_seconds.unwrap_or(0))
    else {
        return;
    };

    if titles[index].duration_seconds.unwrap_or(0) > 0 {
        titles[index].likely_main_title = true;
    }
}

fn is_dvd_unsupported_error(output: &str) -> bool {
    let lower = output.to_lowercase();
    lower.contains("encrypted")
        || lower.contains("libdvdcss")
        || lower.contains("css")
        || lower.contains("scrambled")
        || lower.contains("permission denied")
        || lower.contains("input/output error")
}

fn dvd_tool_error(output: &str, fallback: &str) -> String {
    if is_dvd_unsupported_error(output) {
        return "This DVD is not readable by system tools. Cassette does not bypass DVD DRM."
            .to_owned();
    }

    output
        .lines()
        .rev()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .map(|line| format!("{fallback} {line}"))
        .unwrap_or_else(|| fallback.to_owned())
}

fn cd_track_filename(track_number: u32) -> String {
    format!("{track_number:02} - Track {track_number:02}.flac")
}

fn cd_track_filename_from_metadata(
    track_number: u32,
    metadata_track: Option<&CdRipMetadataTrack>,
) -> (String, Option<String>) {
    let fallback = format!("Track {track_number:02}");
    let title = cd_track_title(track_number, metadata_track);
    let (safe_title, warning) = sanitize_path_component(&title, &fallback);

    (format!("{track_number:02} - {safe_title}.flac"), warning)
}

fn cd_track_title(track_number: u32, metadata_track: Option<&CdRipMetadataTrack>) -> String {
    metadata_track
        .map(|track| track.title.trim())
        .filter(|title| !title.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| format!("Track {track_number:02}"))
}

fn cd_rip_folder_name(metadata: Option<&CdRipMetadata>) -> (String, Option<String>) {
    let Some(metadata) = metadata else {
        return (format!("Cassette Rip {}", rip_folder_timestamp()), None);
    };
    let artist = metadata.album_artist.trim();
    let album = metadata.album_title.trim();

    if artist.is_empty() || album.is_empty() {
        return (format!("Cassette Rip {}", rip_folder_timestamp()), None);
    }

    let year = metadata.year.trim();
    let raw_name = if year.is_empty() {
        format!("{artist} - {album}")
    } else {
        format!("{artist} - {album} ({year})")
    };

    sanitize_path_component(
        &raw_name,
        &format!("Cassette Rip {}", rip_folder_timestamp()),
    )
}

fn unique_child_folder(parent: &Path, folder_name: &str) -> PathBuf {
    let first = parent.join(folder_name);
    if !first.exists() {
        return first;
    }

    for index in 2..1000 {
        let candidate = parent.join(format!("{folder_name} ({index})"));
        if !candidate.exists() {
            return candidate;
        }
    }

    parent.join(format!("{folder_name} {}", rip_folder_timestamp()))
}

#[cfg(any(target_os = "linux", target_os = "windows"))]
fn create_cd_rip_folder(parent: &Path, name: &str) -> Result<PathBuf, String> {
    for index in 1..1000 {
        let folder = if index == 1 {
            parent.join(name)
        } else {
            parent.join(format!("{name} ({index})"))
        };
        match fs::create_dir(&folder) {
            Ok(()) => return Ok(folder),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(format!("Could not create rip folder: {error}")),
        }
    }
    Err("Too many rip folders have this name. Choose a different output folder.".to_owned())
}

fn prepare_cd_cover(
    metadata: Option<&CdRipMetadata>,
    rip_folder: &Path,
) -> (Option<PreparedCdCover>, Option<String>) {
    let Some(cover) = metadata.and_then(|metadata| metadata.cover.as_ref()) else {
        return (None, None);
    };

    let data = match fs::read(&cover.path) {
        Ok(data) => data,
        Err(error) => {
            return (
                None,
                Some(format!(
                    "Cover image could not be read and was not embedded: {error}"
                )),
            );
        }
    };
    let Some((mime_type, extension)) = cover_mime_and_extension(&data, Some(&cover.mime_type))
    else {
        return (
            None,
            Some("Cover image type is unsupported and was not embedded.".to_owned()),
        );
    };
    let save_warning = fs::write(rip_folder.join(format!("cover.{extension}")), &data)
        .err()
        .map(|error| format!("Cover image could not be saved in the rip folder: {error}"));

    (Some(PreparedCdCover { data, mime_type }), save_warning)
}

fn merge_warnings(left: Option<String>, right: Option<String>) -> Option<String> {
    match (left, right) {
        (Some(left), Some(right)) => Some(format!("{left} {right}")),
        (Some(left), None) => Some(left),
        (None, Some(right)) => Some(right),
        (None, None) => None,
    }
}

fn sanitize_path_component(raw: &str, fallback: &str) -> (String, Option<String>) {
    let mut safe = String::with_capacity(raw.len());

    for character in raw.chars() {
        if matches!(character, '/' | '\\')
            || (cfg!(target_os = "windows")
                && matches!(character, '<' | '>' | ':' | '"' | '|' | '?' | '*'))
        {
            safe.push('-');
        } else if !character.is_control() {
            safe.push(character);
        }
    }

    while safe.contains("  ") {
        safe = safe.replace("  ", " ");
    }

    let safe = safe
        .trim()
        .trim_matches(['.', ' '])
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");

    #[cfg(target_os = "windows")]
    let safe = {
        let stem = safe.split('.').next().unwrap_or_default().trim_end();
        let reserved = matches!(
            stem.to_ascii_uppercase().as_str(),
            "CON" | "PRN" | "AUX" | "NUL"
        ) || ["COM", "LPT"].iter().any(|prefix| {
            stem.to_ascii_uppercase()
                .strip_prefix(prefix)
                .is_some_and(|suffix| {
                    matches!(
                        suffix,
                        "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
                    )
                })
        });
        let mut units = 0;
        let name_end = safe
            .char_indices()
            .find_map(|(index, character)| {
                units += character.len_utf16();
                (units > 240).then_some(index)
            })
            .unwrap_or(safe.len());
        let name = safe[..name_end].trim_end_matches(['.', ' ']);
        if reserved {
            format!("_{name}")
        } else {
            name.to_owned()
        }
    };

    if safe.is_empty() {
        return (
            fallback.to_owned(),
            Some(format!("Filename sanitization fallback used for {raw:?}.")),
        );
    }

    let warning =
        (safe != raw.trim()).then(|| format!("Filename characters were sanitized for {raw:?}."));

    (safe, warning)
}

fn write_flac_tags(
    path: &Path,
    metadata: &CdRipMetadata,
    metadata_track: &CdRipMetadataTrack,
    track_total: u32,
    cover: Option<&PreparedCdCover>,
) -> Result<(), String> {
    let mut tagged_file = lofty::read_from_path(path)
        .map_err(|error| format!("Could not read encoded FLAC for tagging: {error}"))?;
    let mut tag = Tag::new(TagType::VorbisComments);

    tag.set_title(cd_track_title(metadata_track.number, Some(metadata_track)));

    if !metadata_track.artist.trim().is_empty() {
        tag.set_artist(metadata_track.artist.trim().to_owned());
    } else if !metadata.album_artist.trim().is_empty() {
        tag.set_artist(metadata.album_artist.trim().to_owned());
    }

    if !metadata.album_title.trim().is_empty() {
        tag.set_album(metadata.album_title.trim().to_owned());
    }

    if !metadata.album_artist.trim().is_empty() {
        tag.insert_text(
            ItemKey::AlbumArtist,
            metadata.album_artist.trim().to_owned(),
        );
    }

    if !metadata.year.trim().is_empty() {
        tag.insert_text(ItemKey::RecordingDate, metadata.year.trim().to_owned());
        tag.insert_text(ItemKey::Year, metadata.year.trim().to_owned());
    }

    tag.set_track(metadata_track.number);
    tag.set_track_total(track_total);

    if let Some(disc_number) = metadata_track.disc_number.or(metadata.disc_number) {
        tag.set_disk(disc_number);
    }

    if !metadata.genre.trim().is_empty() {
        tag.set_genre(metadata.genre.trim().to_owned());
    }

    if let Some(cover) = cover {
        let picture = Picture::unchecked(cover.data.clone())
            .pic_type(PictureType::CoverFront)
            .mime_type(MimeType::from_str(&cover.mime_type))
            .description("Cover")
            .build();
        tag.push_picture(picture);
    }

    tagged_file.insert_tag(tag);
    tagged_file
        .save_to_path(path, WriteOptions::default())
        .map_err(|error| format!("Could not save FLAC tags: {error}"))
}

fn rip_folder_timestamp() -> String {
    let timestamp = unix_timestamp().max(0);
    let days = timestamp / 86_400;
    let seconds_of_day = timestamp % 86_400;
    let (year, month, day) = civil_from_days(days);
    let hour = seconds_of_day / 3_600;
    let minute = (seconds_of_day % 3_600) / 60;
    let second = seconds_of_day % 60;

    format!("{year:04}-{month:02}-{day:02} {hour:02}-{minute:02}-{second:02}")
}

fn civil_from_days(days_since_unix_epoch: i64) -> (i64, i64, i64) {
    let z = days_since_unix_epoch + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = mp + if mp < 10 { 3 } else { -9 };
    let year = year + if month <= 2 { 1 } else { 0 };

    (year, month, day)
}

fn emit_cd_rip_event(app: &AppHandle, event: &str, payload: CdRipEvent) {
    let _ = app.emit(event, payload);
}

impl LibraryDatabase {
    fn open(path: PathBuf) -> Result<Self, LibraryOpenError> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(LibraryOpenError::Directory)?;
        }

        Connection::open(path)
            .and_then(Self::initialize)
            .map_err(LibraryOpenError::Sqlite)
    }

    fn initialize(connection: Connection) -> rusqlite::Result<Self> {
        connection.execute_batch("PRAGMA foreign_keys = ON;")?;
        let mut database = Self {
            connection,
            recovery_notice: None,
        };
        database.migrate()?;
        Ok(database)
    }

    fn open_startup(path: Result<PathBuf, String>) -> rusqlite::Result<Self> {
        let problem = match path {
            Ok(path) => {
                let recovery_path = path.with_file_name("library-recovered.sqlite3");
                let use_recovery =
                    matches!(path.try_exists(), Ok(false)) && recovery_path.is_file();
                let active_path = if use_recovery { &recovery_path } else { &path };
                match Self::open(active_path.clone()) {
                    Ok(mut database) if use_recovery => {
                        database.recovery_notice = Some(format!(
                            "Cassette is using the saved recovery library at {}.",
                            recovery_path.display()
                        ));
                        return Ok(database);
                    }
                    Ok(database) => return Ok(database),
                    Err(error) => {
                        let damaged = matches!(&error, LibraryOpenError::Sqlite(error)
                        if matches!(error.sqlite_error_code(), Some(rusqlite::ErrorCode::DatabaseCorrupt | rusqlite::ErrorCode::NotADatabase)));
                        if damaged && !use_recovery {
                            if let Ok(mut database) = Self::open(recovery_path.clone()) {
                                database.recovery_notice = Some(format!(
                                "Cassette opened a separate recovery library. The damaged database is still at {}. Scan your music folder to rebuild the library.",
                                path.display(),
                            ));
                                return Ok(database);
                            }
                        }
                        format!("{error} ({})", active_path.display())
                    }
                }
            }
            Err(error) => error,
        };
        let mut database = Connection::open_in_memory().and_then(Self::initialize)?;
        database.recovery_notice = Some(format!(
            "{problem}. Cassette is using a temporary library for this session. Restart to retry the saved library."
        ));
        Ok(database)
    }

    fn migrate(&mut self) -> rusqlite::Result<()> {
        self.connection.execute_batch(
            "
            CREATE TABLE IF NOT EXISTS tracks (
                id TEXT PRIMARY KEY NOT NULL,
                title TEXT NOT NULL,
                artist TEXT,
                album TEXT,
                album_artist TEXT,
                genres TEXT NOT NULL DEFAULT '[]',
                track_number INTEGER,
                disc_number INTEGER,
                year INTEGER,
                duration_seconds INTEGER,
                file_path TEXT NOT NULL,
                file_name TEXT NOT NULL,
                extension TEXT NOT NULL,
                modified_time INTEGER,
                file_size INTEGER,
                scanned_at INTEGER NOT NULL,
                cover_art_path TEXT,
                lyrics_path TEXT,
                lyrics_kind TEXT,
                is_favorite INTEGER NOT NULL DEFAULT 0,
                play_count INTEGER NOT NULL DEFAULT 0,
                last_played_at INTEGER
            );

            CREATE TABLE IF NOT EXISTS library_meta (
                key TEXT PRIMARY KEY NOT NULL,
                value TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS library_import_folders (
                library_root TEXT NOT NULL,
                folder TEXT NOT NULL,
                PRIMARY KEY (library_root, folder)
            );

            CREATE TABLE IF NOT EXISTS track_favorites (
                track_id TEXT PRIMARY KEY NOT NULL
            );

            CREATE TABLE IF NOT EXISTS album_covers (
                album_id TEXT PRIMARY KEY NOT NULL,
                cover_path TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS genre_assignments (
                scope TEXT NOT NULL,
                entity_key TEXT NOT NULL,
                genres TEXT NOT NULL DEFAULT '[]',
                updated_at INTEGER NOT NULL,
                PRIMARY KEY (scope, entity_key)
            );

            CREATE TABLE IF NOT EXISTS track_lyrics_settings (
                track_id TEXT PRIMARY KEY NOT NULL,
                offset_seconds REAL NOT NULL DEFAULT 0,
                preferred_source TEXT CHECK(preferred_source IN ('local', 'cached_lrclib') OR preferred_source IS NULL),
                updated_at INTEGER NOT NULL
            );

            CREATE TABLE IF NOT EXISTS ignored_tracks (
                track_id TEXT PRIMARY KEY NOT NULL
            );

            CREATE TABLE IF NOT EXISTS track_lyrics_edits (
                track_id TEXT PRIMARY KEY NOT NULL,
                kind TEXT NOT NULL CHECK(kind IN ('plain', 'synced')),
                body TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS playlists (
                id TEXT PRIMARY KEY NOT NULL,
                name TEXT NOT NULL,
                created_at INTEGER NOT NULL,
                updated_at INTEGER NOT NULL
            );

            CREATE TABLE IF NOT EXISTS playlist_tracks (
                playlist_id TEXT NOT NULL,
                track_id TEXT NOT NULL,
                position INTEGER NOT NULL,
                added_at INTEGER NOT NULL,
                PRIMARY KEY (playlist_id, track_id),
                FOREIGN KEY (playlist_id) REFERENCES playlists(id) ON DELETE CASCADE
            );

            CREATE TABLE IF NOT EXISTS videos (
                id TEXT PRIMARY KEY NOT NULL,
                file_path TEXT NOT NULL UNIQUE,
                file_name TEXT NOT NULL,
                title TEXT NOT NULL,
                artist TEXT,
                show_title TEXT,
                album_or_release TEXT,
                video_type TEXT NOT NULL DEFAULT 'other',
                source TEXT NOT NULL DEFAULT 'local_file',
                release_or_collection TEXT,
                year INTEGER,
                venue TEXT,
                city TEXT,
                country TEXT,
                description_or_notes TEXT,
                duration_seconds INTEGER,
                thumbnail_path TEXT,
                last_position_seconds INTEGER NOT NULL DEFAULT 0,
                play_count INTEGER NOT NULL DEFAULT 0,
                last_played_at INTEGER,
                created_at INTEGER NOT NULL,
                updated_at INTEGER NOT NULL
            );
            ",
        )?;

        if !self.has_column("tracks", "cover_art_path")? {
            self.connection
                .execute("ALTER TABLE tracks ADD COLUMN cover_art_path TEXT", [])?;
        }

        if !self.has_column("tracks", "lyrics_path")? {
            self.connection
                .execute("ALTER TABLE tracks ADD COLUMN lyrics_path TEXT", [])?;
        }

        if !self.has_column("tracks", "lyrics_kind")? {
            self.connection
                .execute("ALTER TABLE tracks ADD COLUMN lyrics_kind TEXT", [])?;
        }

        if !self.has_column("tracks", "is_favorite")? {
            self.connection.execute(
                "ALTER TABLE tracks ADD COLUMN is_favorite INTEGER NOT NULL DEFAULT 0",
                [],
            )?;
        }
        self.connection.execute(
            "INSERT OR IGNORE INTO track_favorites (track_id) SELECT id FROM tracks WHERE is_favorite = 1",
            [],
        )?;

        if !self.has_column("tracks", "genres")? {
            self.connection.execute(
                "ALTER TABLE tracks ADD COLUMN genres TEXT NOT NULL DEFAULT '[]'",
                [],
            )?;
        }

        if !self.has_column("tracks", "play_count")? {
            self.connection.execute(
                "ALTER TABLE tracks ADD COLUMN play_count INTEGER NOT NULL DEFAULT 0",
                [],
            )?;
        }

        if !self.has_column("tracks", "last_played_at")? {
            self.connection
                .execute("ALTER TABLE tracks ADD COLUMN last_played_at INTEGER", [])?;
        }

        if !self.has_column("track_lyrics_settings", "preferred_source")? {
            self.connection.execute(
                "ALTER TABLE track_lyrics_settings ADD COLUMN preferred_source TEXT",
                [],
            )?;
        }

        if !self.has_column("videos", "video_type")? {
            self.connection.execute(
                "ALTER TABLE videos ADD COLUMN video_type TEXT NOT NULL DEFAULT 'live_show'",
                [],
            )?;
        }

        if !self.has_column("videos", "source")? {
            self.connection.execute(
                "ALTER TABLE videos ADD COLUMN source TEXT NOT NULL DEFAULT 'local_file'",
                [],
            )?;
        }

        if !self.has_column("videos", "release_or_collection")? {
            self.connection.execute(
                "ALTER TABLE videos ADD COLUMN release_or_collection TEXT",
                [],
            )?;
            if self.has_column("videos", "album_or_release")? {
                self.connection.execute(
                    "
                    UPDATE videos
                    SET release_or_collection = album_or_release
                    WHERE release_or_collection IS NULL
                        AND album_or_release IS NOT NULL
                        AND trim(album_or_release) != ''
                    ",
                    [],
                )?;
            }
        }

        if !self.has_column("videos", "description_or_notes")? {
            self.connection.execute(
                "ALTER TABLE videos ADD COLUMN description_or_notes TEXT",
                [],
            )?;
        }

        self.migrate_detailed_play_history()?;
        self.migrate_listening_time()?;
        self.migrate_portable_history()?;

        Ok(())
    }

    fn migrate_detailed_play_history(&mut self) -> rusqlite::Result<()> {
        let migration_started_at = unix_timestamp();
        let transaction = self.connection.transaction()?;
        transaction.execute_batch(
            "
            CREATE TABLE IF NOT EXISTS track_play_events (
                event_id TEXT PRIMARY KEY NOT NULL,
                track_id TEXT NOT NULL,
                played_at_utc INTEGER NOT NULL,
                recorded_at_utc INTEGER NOT NULL,
                source TEXT NOT NULL CHECK(source IN ('qualified_play', 'legacy_last_played'))
            );

            CREATE INDEX IF NOT EXISTS idx_track_play_events_played_at_utc
                ON track_play_events (played_at_utc);
            CREATE INDEX IF NOT EXISTS idx_track_play_events_track_played_at_utc
                ON track_play_events (track_id, played_at_utc);
            ",
        )?;

        let detailed_history_already_initialized = transaction
            .query_row(
                "SELECT 1 FROM library_meta WHERE key = 'detailed_play_history_started_at_utc'",
                [],
                |_| Ok(()),
            )
            .optional()?
            .is_some();

        if !detailed_history_already_initialized {
            // Existing totals predate the event ledger. Preserve the one
            // timestamp that is known (the most recent play), but never
            // manufacture dates for the remaining legacy count.
            transaction.execute(
                "
                INSERT OR IGNORE INTO track_play_events (
                    event_id,
                    track_id,
                    played_at_utc,
                    recorded_at_utc,
                    source
                )
                SELECT
                    'legacy-last-played:' || lower(hex(CAST(id AS BLOB))) || ':' || last_played_at,
                    id,
                    last_played_at,
                    ?1,
                    'legacy_last_played'
                FROM tracks
                WHERE play_count > 0 AND last_played_at IS NOT NULL AND last_played_at >= 0
                ",
                [migration_started_at],
            )?;
            transaction.execute(
                "
                INSERT INTO library_meta (key, value)
                VALUES ('detailed_play_history_started_at_utc', ?1)
                ",
                [migration_started_at.to_string()],
            )?;
        }
        transaction.commit()
    }

    fn has_column(&self, table: &str, column: &str) -> rusqlite::Result<bool> {
        let mut statement = self
            .connection
            .prepare(&format!("PRAGMA table_info({table})"))?;
        let columns = statement.query_map([], |row| row.get::<_, String>(1))?;

        for name in columns {
            if name? == column {
                return Ok(true);
            }
        }

        Ok(false)
    }

    fn cached_tracks(&self) -> Result<Vec<Track>, String> {
        let mut statement = self
            .connection
            .prepare(
                "
                SELECT
                    id,
                    title,
                    artist,
                    album,
                    album_artist,
                    track_number,
                    disc_number,
                    year,
                    duration_seconds,
                    file_path,
                    file_name,
                    extension,
                    modified_time,
                    file_size,
                    scanned_at,
                    cover_art_path,
                    lyrics_path,
                    lyrics_kind,
                    is_favorite,
                    genres,
                    play_count,
                    last_played_at
                FROM tracks
                ORDER BY file_path
                ",
            )
            .map_err(|error| format!("Could not read library cache: {error}"))?;

        let tracks = statement
            .query_map([], row_to_track)
            .map_err(|error| format!("Could not read library cache: {error}"))?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(|error| format!("Could not read cached tracks: {error}"))?;
        Ok(tracks)
    }

    fn load_cache(&self) -> Result<LibraryCache, String> {
        let mut tracks = self.cached_tracks()?;
        let genre_assignments = self.genre_assignments()?;
        apply_genre_assignments(&mut tracks, &genre_assignments);
        let scan = self.scan_snapshot()?;

        Ok(LibraryCache {
            folders: scan.folders,
            unavailable_track_ids: scan.unavailable_track_ids,
            ignored_track_ids: self.ignored_track_ids()?,
            tracks,
            album_covers: self.album_covers()?,
            playlists: self.playlists()?,
            last_scanned_folder: self.meta_value("last_scanned_folder")?,
            last_scanned_at: self
                .meta_value("last_scanned_at")?
                .and_then(|value| value.parse::<i64>().ok()),
            recovery_notice: self.recovery_notice.clone(),
        })
    }

    fn album_covers(&self) -> Result<HashMap<String, String>, String> {
        let read = || -> rusqlite::Result<HashMap<String, String>> {
            let mut statement = self
                .connection
                .prepare("SELECT album_id, cover_path FROM album_covers")?;
            let rows =
                statement.query_map([], |row| Ok((row.get(0)?, row.get::<_, String>(1)?)))?;
            rows.collect()
        };
        read().map_err(|error| format!("Could not load album artwork: {error}"))
    }

    fn set_album_cover(
        &mut self,
        album_id: &str,
        directory: &Path,
        image: Option<(Vec<u8>, &'static str)>,
    ) -> Result<HashMap<String, String>, String> {
        if self.connection.path().is_none_or(str::is_empty) {
            return Err(
                "Artwork cannot be saved while Cassette is using a temporary library.".into(),
            );
        }
        cached_album_tracks(self, album_id)?;
        let mut covers = self.album_covers()?;
        let previous = covers.remove(album_id);
        let image_file = image
            .map(
                |(bytes, extension)| -> io::Result<tempfile::NamedTempFile> {
                    fs::create_dir_all(directory)?;
                    let mut output = tempfile::Builder::new()
                        .prefix("user-cover-")
                        .suffix(&format!(".{extension}"))
                        .tempfile_in(directory)?;
                    output.write_all(&bytes)?;
                    output.as_file().sync_all()?;
                    Ok(output)
                },
            )
            .transpose()
            .map_err(|error| format!("Could not copy album artwork: {error}"))?;
        let new_path = image_file
            .map(|file| file.keep().map(|(_, path)| path))
            .transpose()
            .map_err(|error| format!("Could not save album artwork: {error}"))?;
        let result = if let Some(path) = &new_path {
            let path = path.to_string_lossy().into_owned();
            covers.insert(album_id.to_owned(), path.clone());
            self.connection.execute(
                "INSERT OR REPLACE INTO album_covers (album_id, cover_path) VALUES (?1, ?2)",
                params![album_id, path],
            )
        } else {
            self.connection
                .execute("DELETE FROM album_covers WHERE album_id = ?1", [album_id])
        };
        if let Err(error) = result {
            if let Some(path) = new_path {
                let _ = fs::remove_file(path);
            }
            return Err(format!("Could not save album artwork: {error}"));
        }
        if let Some(path) = previous {
            let path = Path::new(&path);
            if path.parent() == Some(directory)
                && path
                    .file_name()
                    .is_some_and(|name| name.to_string_lossy().starts_with("user-cover-"))
            {
                let _ = fs::remove_file(path);
            }
        }
        Ok(covers)
    }

    fn video_library(&self) -> Result<VideoLibrary, String> {
        let mut statement = self
            .connection
            .prepare(
                "
                SELECT
                    id,
                    file_path,
                    file_name,
                    title,
                    artist,
                    video_type,
                    source,
                    release_or_collection,
                    year,
                    venue,
                    city,
                    country,
                    description_or_notes,
                    duration_seconds,
                    thumbnail_path,
                    last_position_seconds,
                    play_count,
                    last_played_at,
                    created_at,
                    updated_at
                FROM videos
                ORDER BY title COLLATE NOCASE ASC, file_name COLLATE NOCASE ASC
                ",
            )
            .map_err(|error| format!("Could not read video library: {error}"))?;
        let videos = statement
            .query_map([], row_to_video)
            .map_err(|error| format!("Could not read video library: {error}"))?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(|error| format!("Could not read video rows: {error}"))?;

        Ok(VideoLibrary {
            videos,
            last_video_folder: self.meta_value("last_video_folder")?,
            last_video_scanned_at: self
                .meta_value("last_video_scanned_at")?
                .and_then(|value| value.parse::<i64>().ok()),
        })
    }

    fn replace_videos(
        &mut self,
        root_path: &Path,
        videos: &mut [VideoEntry],
        scanned_at: i64,
    ) -> Result<(), String> {
        let transaction = self
            .connection
            .transaction()
            .map_err(|error| format!("Could not update video library: {error}"))?;
        let existing_videos = existing_videos_by_id(&transaction)
            .map_err(|error| format!("Could not read existing videos: {error}"))?;
        let scanned_ids = videos
            .iter()
            .map(|video| video.id.clone())
            .collect::<HashSet<_>>();

        for video in videos.iter_mut() {
            if let Some(existing) = existing_videos.get(&video.id) {
                video.title = existing.title.clone();
                video.artist = existing.artist.clone();
                video.video_type = existing.video_type.clone();
                video.source = existing.source.clone();
                video.release_or_collection = existing.release_or_collection.clone();
                video.year = existing.year;
                video.venue = existing.venue.clone();
                video.city = existing.city.clone();
                video.country = existing.country.clone();
                video.description_or_notes = existing.description_or_notes.clone();
                video.last_position_seconds = existing.last_position_seconds;
                video.play_count = existing.play_count;
                video.last_played_at = existing.last_played_at;
                video.created_at = existing.created_at;
            }
        }

        {
            let mut statement = transaction
                .prepare(
                    "
                    INSERT INTO videos (
                        id,
                        file_path,
                        file_name,
                        title,
                        artist,
                        video_type,
                        source,
                        release_or_collection,
                        year,
                        venue,
                        city,
                        country,
                        description_or_notes,
                        duration_seconds,
                        thumbnail_path,
                        last_position_seconds,
                        play_count,
                        last_played_at,
                        created_at,
                        updated_at
                    ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20)
                    ON CONFLICT(id) DO UPDATE SET
                        file_path = excluded.file_path,
                        file_name = excluded.file_name,
                        title = excluded.title,
                        artist = excluded.artist,
                        video_type = excluded.video_type,
                        source = excluded.source,
                        release_or_collection = excluded.release_or_collection,
                        year = excluded.year,
                        venue = excluded.venue,
                        city = excluded.city,
                        country = excluded.country,
                        description_or_notes = excluded.description_or_notes,
                        duration_seconds = excluded.duration_seconds,
                        thumbnail_path = excluded.thumbnail_path,
                        last_position_seconds = excluded.last_position_seconds,
                        play_count = excluded.play_count,
                        last_played_at = excluded.last_played_at,
                        created_at = excluded.created_at,
                        updated_at = excluded.updated_at
                    ",
                )
                .map_err(|error| format!("Could not prepare video cache update: {error}"))?;

            for video in videos.iter() {
                statement
                    .execute(params![
                        &video.id,
                        &video.file_path,
                        &video.file_name,
                        &video.title,
                        &video.artist,
                        &video.video_type,
                        &video.source,
                        &video.release_or_collection,
                        video.year,
                        &video.venue,
                        &video.city,
                        &video.country,
                        &video.description_or_notes,
                        video.duration_seconds,
                        &video.thumbnail_path,
                        video.last_position_seconds,
                        video.play_count,
                        video.last_played_at,
                        video.created_at,
                        video.updated_at,
                    ])
                    .map_err(|error| format!("Could not cache scanned video: {error}"))?;
            }
        }

        let root_prefix = root_path.to_string_lossy().into_owned();
        let existing_under_root = existing_videos
            .values()
            .filter(|video| video.file_path.starts_with(&root_prefix))
            .map(|video| video.id.clone())
            .collect::<Vec<_>>();

        for id in existing_under_root {
            if !scanned_ids.contains(&id) {
                transaction
                    .execute("DELETE FROM videos WHERE id = ?1", [&id])
                    .map_err(|error| format!("Could not remove missing video: {error}"))?;
            }
        }

        upsert_meta(
            &transaction,
            "last_video_folder",
            &root_path.to_string_lossy(),
        )
        .map_err(|error| format!("Could not cache video folder: {error}"))?;
        upsert_meta(
            &transaction,
            "last_video_scanned_at",
            &scanned_at.to_string(),
        )
        .map_err(|error| format!("Could not cache video scan time: {error}"))?;

        transaction
            .commit()
            .map_err(|error| format!("Could not save video library: {error}"))?;

        Ok(())
    }

    fn video_by_id(&self, id: &str) -> Result<Option<VideoEntry>, String> {
        self.connection
            .query_row(
                "
                SELECT
                    id,
                    file_path,
                    file_name,
                    title,
                    artist,
                    video_type,
                    source,
                    release_or_collection,
                    year,
                    venue,
                    city,
                    country,
                    description_or_notes,
                    duration_seconds,
                    thumbnail_path,
                    last_position_seconds,
                    play_count,
                    last_played_at,
                    created_at,
                    updated_at
                FROM videos
                WHERE id = ?1
                ",
                [id],
                row_to_video,
            )
            .optional()
            .map_err(|error| format!("Could not read video: {error}"))
    }

    fn upsert_video(&mut self, video: VideoEntry) -> Result<VideoEntry, String> {
        self.connection
            .execute(
                "
                INSERT INTO videos (
                    id,
                    file_path,
                    file_name,
                    title,
                    artist,
                    video_type,
                    source,
                    release_or_collection,
                    year,
                    venue,
                    city,
                    country,
                    description_or_notes,
                    duration_seconds,
                    thumbnail_path,
                    last_position_seconds,
                    play_count,
                    last_played_at,
                    created_at,
                    updated_at
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20)
                ON CONFLICT(id) DO UPDATE SET
                    file_path = excluded.file_path,
                    file_name = excluded.file_name,
                    title = excluded.title,
                    artist = excluded.artist,
                    video_type = excluded.video_type,
                    source = excluded.source,
                    release_or_collection = excluded.release_or_collection,
                    year = excluded.year,
                    venue = excluded.venue,
                    city = excluded.city,
                    country = excluded.country,
                    description_or_notes = excluded.description_or_notes,
                    duration_seconds = excluded.duration_seconds,
                    thumbnail_path = excluded.thumbnail_path,
                    updated_at = excluded.updated_at
                ",
                params![
                    &video.id,
                    &video.file_path,
                    &video.file_name,
                    &video.title,
                    &video.artist,
                    &video.video_type,
                    &video.source,
                    &video.release_or_collection,
                    video.year,
                    &video.venue,
                    &video.city,
                    &video.country,
                    &video.description_or_notes,
                    video.duration_seconds,
                    &video.thumbnail_path,
                    video.last_position_seconds,
                    video.play_count,
                    video.last_played_at,
                    video.created_at,
                    video.updated_at,
                ],
            )
            .map_err(|error| format!("Could not save imported video: {error}"))?;

        self.video_by_id(&video.id)?
            .ok_or_else(|| "Imported video was not saved.".to_owned())
    }

    fn update_video_info(&self, id: &str, info: VideoInfoUpdate) -> Result<VideoEntry, String> {
        let title = clean_text(Some(info.title)).unwrap_or_else(|| "Untitled Video".to_owned());
        let updated = self
            .connection
            .execute(
                "
                UPDATE videos
                SET title = ?2,
                    artist = ?3,
                    video_type = ?4,
                    release_or_collection = ?5,
                    year = ?6,
                    venue = ?7,
                    city = ?8,
                    country = ?9,
                    description_or_notes = ?10,
                    updated_at = ?11
                WHERE id = ?1
                ",
                params![
                    id,
                    title,
                    clean_text(info.artist),
                    normalize_video_type(&info.video_type),
                    clean_text(info.release_or_collection),
                    info.year,
                    clean_text(info.venue),
                    clean_text(info.city),
                    clean_text(info.country),
                    clean_text(info.description_or_notes),
                    unix_timestamp(),
                ],
            )
            .map_err(|error| format!("Could not save video info: {error}"))?;

        if updated == 0 {
            return Err("Video is not in the library.".to_owned());
        }

        self.video_by_id(id)?
            .ok_or_else(|| "Video is not in the library.".to_owned())
    }

    fn update_video_progress(
        &self,
        id: &str,
        last_position_seconds: u32,
        increment_play_count: bool,
    ) -> Result<VideoEntry, String> {
        let played_at = if increment_play_count {
            Some(unix_timestamp())
        } else {
            None
        };
        let updated = if increment_play_count {
            self.connection.execute(
                "
                UPDATE videos
                SET last_position_seconds = ?2,
                    play_count = play_count + 1,
                    last_played_at = ?3,
                    updated_at = ?3
                WHERE id = ?1
                ",
                params![id, last_position_seconds, played_at],
            )
        } else {
            self.connection.execute(
                "
                UPDATE videos
                SET last_position_seconds = ?2,
                    updated_at = ?3
                WHERE id = ?1
                ",
                params![id, last_position_seconds, unix_timestamp()],
            )
        }
        .map_err(|error| format!("Could not save video progress: {error}"))?;

        if updated == 0 {
            return Err("Video is not in the library.".to_owned());
        }

        self.video_by_id(id)?
            .ok_or_else(|| "Video is not in the library.".to_owned())
    }

    fn imported_library_folders(&self, root: &Path) -> Result<Vec<PathBuf>, String> {
        let mut query = self
            .connection
            .prepare(
                "SELECT folder FROM library_import_folders WHERE library_root = ?1 ORDER BY folder",
            )
            .map_err(|error| format!("Could not read imported library folders: {error}"))?;
        let folders = query
            .query_map([root.to_string_lossy().as_ref()], |row| {
                row.get::<_, String>(0).map(PathBuf::from)
            })
            .map_err(|error| format!("Could not read imported library folders: {error}"))?;
        folders
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(|error| format!("Could not read imported library folders: {error}"))
    }

    fn active_library_roots(&self) -> Result<Vec<PathBuf>, String> {
        let primary = self
            .meta_value("last_scanned_folder")?
            .map(PathBuf::from)
            .ok_or_else(|| "No active library folder is configured.".to_owned())?;
        let extras = self.imported_library_folders(&primary)?;
        Ok(std::iter::once(primary).chain(extras).collect())
    }

    fn scan_roots(&self, selected: &Path, append: bool) -> Result<(PathBuf, Vec<PathBuf>), String> {
        let current = self.meta_value("last_scanned_folder")?.map(PathBuf::from);
        let primary = if append {
            current.as_deref().unwrap_or(selected)
        } else {
            selected
        };
        Ok((
            primary.to_path_buf(),
            self.imported_library_folders(primary)?,
        ))
    }

    #[cfg(test)]
    fn plan_scan(
        &self,
        selected: &Path,
        append: bool,
    ) -> Result<(PathBuf, Vec<PathBuf>, Option<PathBuf>), String> {
        let (primary, extras) = self.scan_roots(selected, append)?;
        let (extras, added) = plan_import_folders(selected, append, &primary, extras)?;
        Ok((primary, extras, added))
    }

    #[cfg(test)]
    fn replace_library(
        &mut self,
        root_path: &Path,
        tracks: &mut [Track],
        scanned_at: i64,
    ) -> Result<(), String> {
        let fingerprints =
            portable_history::fingerprint_scan_history(self.history_paths_for_scan(tracks)?);
        self.replace_library_with_import(root_path, tracks, scanned_at, None, &fingerprints, None)
    }

    fn replace_library_with_import(
        &mut self,
        root_path: &Path,
        tracks: &mut [Track],
        scanned_at: i64,
        added_folder: Option<&Path>,
        fingerprints: &HashMap<String, String>,
        scan_snapshot: Option<&library_scan::ScanSnapshot>,
    ) -> Result<(), String> {
        let removed_history = self.removed_history_references(tracks, fingerprints)?;
        let transaction = self
            .connection
            .transaction()
            .map_err(|error| format!("Could not update library cache: {error}"))?;
        let favorite_track_ids = favorite_track_ids(&transaction)
            .map_err(|error| format!("Could not read favorite tracks: {error}"))?;
        let playback_history = playback_history_by_id(&transaction)
            .map_err(|error| format!("Could not read playback history: {error}"))?;

        portable_history::archive_removed_history(&transaction, &removed_history)?;

        transaction
            .execute("DELETE FROM tracks", [])
            .map_err(|error| format!("Could not clear library cache: {error}"))?;

        {
            let mut statement = transaction
                .prepare(
                    "
                    INSERT INTO tracks (
                        id,
                        title,
                        artist,
                        album,
                        album_artist,
                        genres,
                        track_number,
                        disc_number,
                        year,
                        duration_seconds,
                        file_path,
                        file_name,
                        extension,
                        modified_time,
                        file_size,
                        scanned_at,
                        cover_art_path,
                        lyrics_path,
                        lyrics_kind,
                        is_favorite,
                        play_count,
                        last_played_at
                    ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?22)
                    ",
                )
                .map_err(|error| format!("Could not prepare library cache update: {error}"))?;

            for track in tracks.iter_mut() {
                track.is_favorite = track.is_favorite || favorite_track_ids.contains(&track.id);
                if let Some(history) = playback_history.get(&track.id) {
                    track.play_count = history.play_count;
                    track.last_played_at = history.last_played_at;
                }
                let genres_json =
                    serde_json::to_string(&track.genres).unwrap_or_else(|_| "[]".to_owned());
                statement
                    .execute(params![
                        &track.id,
                        &track.title,
                        &track.artist,
                        &track.album,
                        &track.album_artist,
                        &genres_json,
                        track.track_number,
                        track.disc_number,
                        track.year,
                        track.duration_seconds,
                        &track.file_path,
                        &track.file_name,
                        &track.extension,
                        track.modified_time,
                        track.file_size,
                        track.scanned_at,
                        &track.cover_art_path,
                        &track.lyrics_path,
                        &track.lyrics_kind,
                        track.is_favorite,
                        track.play_count,
                        track.last_played_at,
                    ])
                    .map_err(|error| format!("Could not cache scanned track: {error}"))?;
            }
        }

        transaction.execute(
            "INSERT OR IGNORE INTO track_favorites (track_id) SELECT id FROM tracks WHERE is_favorite = 1",
            [],
        ).map_err(|error| format!("Could not preserve favorite tracks: {error}"))?;

        portable_history::restore_readded_history(&transaction, tracks, fingerprints)?;

        upsert_meta(
            &transaction,
            "last_scanned_folder",
            &root_path.to_string_lossy(),
        )
        .map_err(|error| format!("Could not cache scanned folder: {error}"))?;
        upsert_meta(&transaction, "last_scanned_at", &scanned_at.to_string())
            .map_err(|error| format!("Could not cache scan time: {error}"))?;
        if let Some(snapshot) = scan_snapshot {
            let payload = serde_json::to_string(snapshot)
                .map_err(|error| format!("Could not encode scan results: {error}"))?;
            upsert_meta(&transaction, "library_scan_snapshot", &payload)
                .map_err(|error| format!("Could not save scan results: {error}"))?;
        }
        if let Some(folder) = added_folder {
            transaction.execute(
                "INSERT OR IGNORE INTO library_import_folders (library_root, folder) VALUES (?1, ?2)",
                params![root_path.to_string_lossy(), folder.to_string_lossy()],
            ).map_err(|error| format!("Could not save the imported folder: {error}"))?;
        }

        transaction
            .commit()
            .map_err(|error| format!("Could not save library cache: {error}"))?;

        let genre_assignments = self.genre_assignments()?;
        apply_genre_assignments(tracks, &genre_assignments);

        Ok(())
    }

    fn update_cached_track(&mut self, track: &mut Track) -> Result<(), String> {
        self.update_cached_tracks(std::slice::from_mut(track))
    }

    fn update_cached_tracks(&mut self, tracks: &mut [Track]) -> Result<(), String> {
        let favorite_track_ids = favorite_track_ids(&self.connection)
            .map_err(|error| format!("Could not read favorite tracks: {error}"))?;
        let playback_history = playback_history_by_id(&self.connection)
            .map_err(|error| format!("Could not read playback history: {error}"))?;
        let genre_assignments = self.genre_assignments()?;

        for track in tracks.iter_mut() {
            track.is_favorite = track.is_favorite || favorite_track_ids.contains(&track.id);
            if let Some(history) = playback_history.get(&track.id) {
                track.play_count = history.play_count;
                track.last_played_at = history.last_played_at;
            }
        }

        let transaction = self
            .connection
            .transaction()
            .map_err(|error| format!("Could not start cached track update: {error}"))?;
        {
            let mut statement = transaction
                .prepare(
                "
                INSERT INTO tracks (
                    id,
                    title,
                    artist,
                    album,
                    album_artist,
                    genres,
                    track_number,
                    disc_number,
                    year,
                    duration_seconds,
                    file_path,
                    file_name,
                    extension,
                    modified_time,
                    file_size,
                    scanned_at,
                    cover_art_path,
                    lyrics_path,
                    lyrics_kind,
                    is_favorite,
                    play_count,
                    last_played_at
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?22)
                ON CONFLICT(id) DO UPDATE SET
                    title = excluded.title,
                    artist = excluded.artist,
                    album = excluded.album,
                    album_artist = excluded.album_artist,
                    genres = excluded.genres,
                    track_number = excluded.track_number,
                    disc_number = excluded.disc_number,
                    year = excluded.year,
                    duration_seconds = excluded.duration_seconds,
                    file_path = excluded.file_path,
                    file_name = excluded.file_name,
                    extension = excluded.extension,
                    modified_time = excluded.modified_time,
                    file_size = excluded.file_size,
                    scanned_at = excluded.scanned_at,
                    cover_art_path = excluded.cover_art_path,
                    lyrics_path = excluded.lyrics_path,
                    lyrics_kind = excluded.lyrics_kind,
                    is_favorite = excluded.is_favorite,
                    play_count = excluded.play_count,
                    last_played_at = excluded.last_played_at
                ",
            )
                .map_err(|error| format!("Could not prepare cached track update: {error}"))?;

            for track in tracks.iter() {
                let genres_json =
                    serde_json::to_string(&track.genres).unwrap_or_else(|_| "[]".to_owned());
                statement
                    .execute(params![
                        &track.id,
                        &track.title,
                        &track.artist,
                        &track.album,
                        &track.album_artist,
                        &genres_json,
                        track.track_number,
                        track.disc_number,
                        track.year,
                        track.duration_seconds,
                        &track.file_path,
                        &track.file_name,
                        &track.extension,
                        track.modified_time,
                        track.file_size,
                        track.scanned_at,
                        &track.cover_art_path,
                        &track.lyrics_path,
                        &track.lyrics_kind,
                        track.is_favorite,
                        track.play_count,
                        track.last_played_at,
                    ])
                    .map_err(|error| format!("Could not update cached track: {error}"))?;
            }
        }

        transaction
            .commit()
            .map_err(|error| format!("Could not commit cached track update: {error}"))?;

        apply_genre_assignments(tracks, &genre_assignments);

        Ok(())
    }

    fn meta_value(&self, key: &str) -> Result<Option<String>, String> {
        self.connection
            .query_row(
                "SELECT value FROM library_meta WHERE key = ?1",
                [key],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .map_err(|error| format!("Could not read library metadata: {error}"))
    }

    fn toggle_favorite(&self, id: &str) -> Result<bool, String> {
        let transaction = self
            .connection
            .unchecked_transaction()
            .map_err(|error| format!("Could not update favorite state: {error}"))?;
        let current = transaction
            .query_row(
                "SELECT is_favorite FROM tracks WHERE id = ?1",
                [id],
                |row| row.get::<_, bool>(0),
            )
            .optional()
            .map_err(|error| format!("Could not read favorite state: {error}"))?
            .ok_or_else(|| "Track is not in the library cache.".to_owned())?;
        let next = !current;

        write_track_favorite(&transaction, id, next)?;
        transaction
            .commit()
            .map_err(|error| format!("Could not save favorite state: {error}"))?;

        Ok(next)
    }

    fn track_by_id(&self, id: &str) -> Result<Option<Track>, String> {
        let mut statement = self
            .connection
            .prepare(
                "
                SELECT
                    id,
                    title,
                    artist,
                    album,
                    album_artist,
                    track_number,
                    disc_number,
                    year,
                    duration_seconds,
                    file_path,
                    file_name,
                    extension,
                    modified_time,
                    file_size,
                    scanned_at,
                    cover_art_path,
                    lyrics_path,
                    lyrics_kind,
                    is_favorite,
                    genres,
                    play_count,
                    last_played_at
                FROM tracks
                WHERE id = ?1
                ",
            )
            .map_err(|error| format!("Could not prepare track lookup: {error}"))?;
        let mut track = statement
            .query_row([id], row_to_track)
            .optional()
            .map_err(|error| format!("Could not read cached track: {error}"))?;

        if let Some(track) = track.as_mut() {
            let genre_assignments = self.genre_assignments()?;
            apply_genre_assignments(std::slice::from_mut(track), &genre_assignments);
        }

        Ok(track)
    }

    fn lyrics_settings(&self, track_id: &str) -> Result<TrackLyricsSettings, String> {
        self.connection
            .query_row(
                "
                SELECT offset_seconds, preferred_source
                FROM track_lyrics_settings
                WHERE track_id = ?1
                ",
                [track_id],
                |row| {
                    let preferred_source = row
                        .get::<_, Option<String>>(1)?
                        .filter(|source| matches!(source.as_str(), "local" | "cached_lrclib"));
                    Ok(TrackLyricsSettings {
                        offset_seconds: row.get::<_, f64>(0)?,
                        preferred_source,
                    })
                },
            )
            .optional()
            .map(|settings| settings.unwrap_or_default())
            .map_err(|error| format!("Could not read lyrics settings: {error}"))
    }

    fn set_lyrics_offset(&self, track_id: &str, offset_seconds: f64) -> Result<f64, String> {
        let clamped_offset = offset_seconds.clamp(-5.0, 5.0);

        self.connection
            .execute(
                "
                INSERT INTO track_lyrics_settings (track_id, offset_seconds, updated_at)
                VALUES (?1, ?2, ?3)
                ON CONFLICT(track_id) DO UPDATE SET
                    offset_seconds = excluded.offset_seconds,
                    updated_at = excluded.updated_at
                ",
                params![track_id, clamped_offset, unix_timestamp()],
            )
            .map_err(|error| format!("Could not save lyrics offset: {error}"))?;

        Ok(clamped_offset)
    }

    fn set_lyrics_preferred_source(
        &self,
        track_id: &str,
        preferred_source: Option<&str>,
    ) -> Result<(), String> {
        if let Some(source) = preferred_source {
            if !matches!(source, "local" | "cached_lrclib") {
                return Err("Unsupported lyrics source preference.".to_owned());
            }
        }

        self.connection
            .execute(
                "
                INSERT INTO track_lyrics_settings (track_id, preferred_source, updated_at)
                VALUES (?1, ?2, ?3)
                ON CONFLICT(track_id) DO UPDATE SET
                    preferred_source = excluded.preferred_source,
                    updated_at = excluded.updated_at
                ",
                params![track_id, preferred_source, unix_timestamp()],
            )
            .map_err(|error| format!("Could not save lyrics source preference: {error}"))?;

        Ok(())
    }

    #[cfg(test)]
    fn record_play(&mut self, id: &str, event_id: &str) -> Result<Track, String> {
        self.record_play_at(id, event_id, unix_timestamp())
    }

    fn record_play_at(
        &mut self,
        id: &str,
        event_id: &str,
        played_at: i64,
    ) -> Result<Track, String> {
        validate_play_event_id(event_id)?;
        let removed = self
            .connection
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM removed_listening_sessions WHERE session_id = ?1)",
                [event_id],
                |row| row.get::<_, bool>(0),
            )
            .map_err(|error| error.to_string())?;
        if removed || self.is_track_ignored(id)? {
            return self
                .track_by_id(id)?
                .ok_or_else(|| "Track is no longer in the library.".into());
        }
        self.cache_history_reference(id);
        let transaction = self
            .connection
            .transaction()
            .map_err(|error| format!("Could not begin playback history update: {error}"))?;
        let inserted = transaction
            .execute(
                "
                INSERT OR IGNORE INTO track_play_events (
                    event_id,
                    track_id,
                    played_at_utc,
                    recorded_at_utc,
                    source
                ) VALUES (?1, ?2, ?3, ?4, 'qualified_play')
                ",
                params![event_id, id, played_at, unix_timestamp()],
            )
            .map_err(|error| format!("Could not record playback event: {error}"))?;

        if inserted == 0 {
            let existing_track_id = transaction
                .query_row(
                    "SELECT track_id FROM track_play_events WHERE event_id = ?1",
                    [event_id],
                    |row| row.get::<_, String>(0),
                )
                .map_err(|error| format!("Could not verify playback event: {error}"))?;

            if existing_track_id != id {
                return Err("Playback event identifier belongs to another track.".to_owned());
            }

            transaction
                .commit()
                .map_err(|error| format!("Could not finish playback history update: {error}"))?;
            return self
                .track_by_id(id)?
                .ok_or_else(|| "Track is not in the library cache.".to_owned());
        }

        let updated = transaction
            .execute(
                "
                UPDATE tracks
                SET play_count = play_count + 1,
                    last_played_at = MAX(COALESCE(last_played_at, 0), ?2)
                WHERE id = ?1
                ",
                params![id, played_at],
            )
            .map_err(|error| format!("Could not update playback total: {error}"))?;

        if updated == 0 {
            return Err("Track is not in the library cache.".to_owned());
        }

        transaction
            .commit()
            .map_err(|error| format!("Could not save playback history: {error}"))?;

        self.track_by_id(id)?
            .ok_or_else(|| "Track is not in the library cache.".to_owned())
    }

    fn set_genres(
        &self,
        scope: &str,
        entity_key: &str,
        genres: Vec<String>,
    ) -> Result<Vec<Track>, String> {
        let genres = normalize_manual_genres(genres);

        if genres.is_empty() {
            self.connection
                .execute(
                    "DELETE FROM genre_assignments WHERE scope = ?1 AND entity_key = ?2",
                    params![scope, entity_key],
                )
                .map_err(|error| format!("Could not clear genre assignment: {error}"))?;
        } else {
            let genres_json = serde_json::to_string(&genres).unwrap_or_else(|_| "[]".to_owned());
            self.connection
                .execute(
                    "
                    INSERT INTO genre_assignments (scope, entity_key, genres, updated_at)
                    VALUES (?1, ?2, ?3, ?4)
                    ON CONFLICT(scope, entity_key) DO UPDATE SET
                        genres = excluded.genres,
                        updated_at = excluded.updated_at
                    ",
                    params![scope, entity_key, genres_json, unix_timestamp()],
                )
                .map_err(|error| format!("Could not save genre assignment: {error}"))?;
        }

        self.load_cache().map(|cache| cache.tracks)
    }

    fn playlists(&self) -> Result<Vec<Playlist>, String> {
        let mut statement = self
            .connection
            .prepare(
                "
                SELECT id, name, created_at, updated_at
                FROM playlists
                ORDER BY created_at ASC
                ",
            )
            .map_err(|error| format!("Could not read playlists: {error}"))?;
        let rows = statement
            .query_map([], |row| {
                Ok(Playlist {
                    id: row.get(0)?,
                    name: row.get(1)?,
                    created_at: row.get(2)?,
                    updated_at: row.get(3)?,
                    track_ids: Vec::new(),
                })
            })
            .map_err(|error| format!("Could not read playlists: {error}"))?;
        let mut playlists = rows
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(|error| format!("Could not read playlist rows: {error}"))?;

        for playlist in &mut playlists {
            playlist.track_ids = self.playlist_track_ids(&playlist.id)?;
        }

        Ok(playlists)
    }

    fn playlist_by_id(&self, playlist_id: &str) -> Result<Playlist, String> {
        let mut playlist = self
            .connection
            .query_row(
                "
                SELECT id, name, created_at, updated_at
                FROM playlists
                WHERE id = ?1
                ",
                [playlist_id],
                |row| {
                    Ok(Playlist {
                        id: row.get(0)?,
                        name: row.get(1)?,
                        created_at: row.get(2)?,
                        updated_at: row.get(3)?,
                        track_ids: Vec::new(),
                    })
                },
            )
            .optional()
            .map_err(|error| format!("Could not read playlist: {error}"))?
            .ok_or_else(|| "Playlist does not exist.".to_owned())?;
        playlist.track_ids = self.playlist_track_ids(playlist_id)?;

        Ok(playlist)
    }

    fn playlist_track_ids(&self, playlist_id: &str) -> Result<Vec<String>, String> {
        let mut statement = self
            .connection
            .prepare(
                "
                SELECT track_id
                FROM playlist_tracks
                WHERE playlist_id = ?1
                ORDER BY position ASC
                ",
            )
            .map_err(|error| format!("Could not read playlist tracks: {error}"))?;

        let track_ids = statement
            .query_map([playlist_id], |row| row.get::<_, String>(0))
            .map_err(|error| format!("Could not read playlist tracks: {error}"))?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(|error| format!("Could not read playlist track rows: {error}"))?;

        Ok(track_ids)
    }

    fn create_playlist(&self, name: &str) -> Result<Playlist, String> {
        let name = name.trim();

        if name.is_empty() {
            return Err("Playlist name is required.".to_owned());
        }

        if self.playlist_name_exists(name)? {
            return Err("A playlist with this name already exists.".to_owned());
        }

        let now = unix_timestamp();
        let id = format!("playlist-{}", unique_timestamp_nanos());

        self.connection
            .execute(
                "
                INSERT INTO playlists (id, name, created_at, updated_at)
                VALUES (?1, ?2, ?3, ?3)
                ",
                params![id, name, now],
            )
            .map_err(|error| format!("Could not create playlist: {error}"))?;

        self.playlist_by_id(&id)
    }

    fn rename_playlist(&self, playlist_id: &str, name: &str) -> Result<Playlist, String> {
        self.playlist_by_id(playlist_id)?;
        let name = name.trim();

        if name.is_empty() {
            return Err("Playlist name is required.".to_owned());
        }

        if self.playlist_name_exists_for_other_playlist(playlist_id, name)? {
            return Err("A playlist with this name already exists.".to_owned());
        }

        let now = unix_timestamp();
        let changed = self
            .connection
            .execute(
                "
                UPDATE playlists
                SET name = ?2,
                    updated_at = ?3
                WHERE id = ?1
                ",
                params![playlist_id, name, now],
            )
            .map_err(|error| format!("Could not rename playlist: {error}"))?;

        if changed == 0 {
            return Err("Playlist does not exist.".to_owned());
        }

        self.playlist_by_id(playlist_id)
    }

    fn delete_playlist(&self, playlist_id: &str) -> Result<(), String> {
        self.playlist_by_id(playlist_id)?;

        let changed = self
            .connection
            .execute("DELETE FROM playlists WHERE id = ?1", [playlist_id])
            .map_err(|error| format!("Could not delete playlist: {error}"))?;

        if changed == 0 {
            return Err("Playlist does not exist.".to_owned());
        }

        Ok(())
    }

    fn add_track_to_playlist(&self, playlist_id: &str, track_id: &str) -> Result<Playlist, String> {
        let playlist = self.playlist_by_id(playlist_id)?;

        if self.track_by_id(track_id)?.is_none() {
            return Err("Track is not in the library cache.".to_owned());
        }

        if playlist.track_ids.iter().any(|id| id == track_id) {
            return Err("Track is already in this playlist.".to_owned());
        }
        self.add_selected_tracks_to_playlist(Some(playlist_id), None, &[track_id.to_owned()])
    }

    fn add_selected_tracks_to_playlist(
        &self,
        playlist_id: Option<&str>,
        new_name: Option<&str>,
        tracks: &[String],
    ) -> Result<Playlist, String> {
        let transaction = self
            .connection
            .unchecked_transaction()
            .map_err(|error| error.to_string())?;
        let playlist = match (playlist_id, new_name) {
            (Some(id), None) => self.playlist_by_id(id)?,
            (None, Some(name)) => self.create_playlist(name)?,
            _ => return Err("Choose a playlist.".into()),
        };
        let playlist_id = &playlist.id;
        let now = unix_timestamp();
        let mut position = transaction
            .query_row(
                "
                SELECT COALESCE(MAX(position), -1) + 1
                FROM playlist_tracks
                WHERE playlist_id = ?1
                ",
                [playlist_id],
                |row| row.get::<_, i64>(0),
            )
            .map_err(|error| format!("Could not read playlist position: {error}"))?;
        let first_position = position;
        for track_id in tracks {
            let exists = transaction
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM tracks WHERE id = ?1)",
                    [track_id],
                    |row| row.get::<_, bool>(0),
                )
                .map_err(|error| error.to_string())?;
            if !exists {
                return Err("A selected track is no longer in the library.".into());
            }
            let inserted = transaction
                .execute(
                    "INSERT INTO playlist_tracks (playlist_id, track_id, position, added_at)
                 VALUES (?1, ?2, ?3, ?4) ON CONFLICT(playlist_id, track_id) DO NOTHING",
                    params![playlist_id, track_id, position, now],
                )
                .map_err(|error| format!("Could not add tracks to playlist: {error}"))?;
            position += inserted as i64;
        }
        if position > first_position {
            self.touch_playlist(playlist_id, now)?;
        }
        transaction
            .commit()
            .map_err(|error| format!("Could not save playlist: {error}"))?;
        self.playlist_by_id(playlist_id)
    }

    fn remove_track_from_playlist(
        &self,
        playlist_id: &str,
        track_id: &str,
    ) -> Result<Playlist, String> {
        self.playlist_by_id(playlist_id)?;

        let now = unix_timestamp();
        let changed = self
            .connection
            .execute(
                "DELETE FROM playlist_tracks WHERE playlist_id = ?1 AND track_id = ?2",
                params![playlist_id, track_id],
            )
            .map_err(|error| format!("Could not remove track from playlist: {error}"))?;

        if changed > 0 {
            self.compact_playlist_positions(playlist_id)?;
            self.touch_playlist(playlist_id, now)?;
        }

        self.playlist_by_id(playlist_id)
    }

    fn move_playlist_track(
        &self,
        playlist_id: &str,
        track_id: &str,
        direction: &str,
    ) -> Result<Playlist, String> {
        self.playlist_by_id(playlist_id)?;
        self.compact_playlist_positions(playlist_id)?;

        let direction = direction.trim().to_lowercase();
        let current_position = self
            .connection
            .query_row(
                "
                SELECT position
                FROM playlist_tracks
                WHERE playlist_id = ?1 AND track_id = ?2
                ",
                params![playlist_id, track_id],
                |row| row.get::<_, i64>(0),
            )
            .optional()
            .map_err(|error| format!("Could not read playlist track: {error}"))?
            .ok_or_else(|| "Track is not in this playlist.".to_owned())?;

        let neighbor = match direction.as_str() {
            "up" => "pt.position < ?2 ORDER BY pt.position DESC",
            "down" => "pt.position > ?2 ORDER BY pt.position ASC",
            _ => return Err("Move direction must be up or down.".to_owned()),
        };

        let Some((target_track_id, target_position)) = self
            .connection
            .query_row(
                &format!(
                    "SELECT pt.track_id, pt.position FROM playlist_tracks pt
                          JOIN tracks ON tracks.id = pt.track_id
                          WHERE pt.playlist_id = ?1 AND {neighbor} LIMIT 1"
                ),
                params![playlist_id, current_position],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)),
            )
            .optional()
            .map_err(|error| format!("Could not read playlist track: {error}"))?
        else {
            return self.playlist_by_id(playlist_id);
        };

        self.connection
            .execute(
                "
                UPDATE playlist_tracks
                SET position = CASE track_id
                    WHEN ?2 THEN ?4
                    WHEN ?3 THEN ?5
                    ELSE position
                END
                WHERE playlist_id = ?1 AND track_id IN (?2, ?3)
                ",
                params![
                    playlist_id,
                    track_id,
                    target_track_id,
                    target_position,
                    current_position,
                ],
            )
            .map_err(|error| format!("Could not move playlist track: {error}"))?;
        self.touch_playlist(playlist_id, unix_timestamp())?;

        self.playlist_by_id(playlist_id)
    }

    fn touch_playlist(&self, playlist_id: &str, updated_at: i64) -> Result<(), String> {
        let changed = self
            .connection
            .execute(
                "UPDATE playlists SET updated_at = ?2 WHERE id = ?1",
                params![playlist_id, updated_at],
            )
            .map_err(|error| format!("Could not update playlist: {error}"))?;

        if changed == 0 {
            return Err("Playlist does not exist.".to_owned());
        }

        Ok(())
    }

    fn playlist_name_exists(&self, name: &str) -> Result<bool, String> {
        self.playlist_name_exists_for_other_playlist("", name)
    }

    fn playlist_name_exists_for_other_playlist(
        &self,
        playlist_id: &str,
        name: &str,
    ) -> Result<bool, String> {
        let normalized_name = normalize_playlist_name(name);
        let mut statement = self
            .connection
            .prepare("SELECT id, name FROM playlists")
            .map_err(|error| format!("Could not read playlists: {error}"))?;
        let existing_playlists = statement
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(|error| format!("Could not read playlists: {error}"))?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(|error| format!("Could not read playlist rows: {error}"))?;

        Ok(existing_playlists
            .iter()
            .any(|(existing_id, existing_name)| {
                existing_id != playlist_id
                    && normalize_playlist_name(existing_name) == normalized_name
            }))
    }

    fn compact_playlist_positions(&self, playlist_id: &str) -> Result<(), String> {
        let track_ids = self.playlist_track_ids(playlist_id)?;

        for (position, track_id) in track_ids.iter().enumerate() {
            self.connection
                .execute(
                    "
                    UPDATE playlist_tracks
                    SET position = ?3
                    WHERE playlist_id = ?1 AND track_id = ?2
                    ",
                    params![playlist_id, track_id, position as i64],
                )
                .map_err(|error| format!("Could not update playlist order: {error}"))?;
        }

        Ok(())
    }

    fn genre_assignments(&self) -> Result<GenreAssignmentMaps, String> {
        let mut statement = self
            .connection
            .prepare("SELECT scope, entity_key, genres FROM genre_assignments")
            .map_err(|error| format!("Could not read genre assignments: {error}"))?;
        let rows = statement
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            })
            .map_err(|error| format!("Could not read genre assignments: {error}"))?;
        let mut assignments = GenreAssignmentMaps::default();

        for row in rows {
            let (scope, entity_key, genres_json) =
                row.map_err(|error| format!("Could not read genre assignment: {error}"))?;
            let genres = parse_assigned_genres(genres_json);

            if genres.is_empty() {
                continue;
            }

            match scope.as_str() {
                GENRE_SCOPE_ALBUM => {
                    assignments.albums.insert(entity_key, genres);
                }
                GENRE_SCOPE_ARTIST => {
                    assignments.artists.insert(entity_key, genres);
                }
                _ => {}
            }
        }

        Ok(assignments)
    }
}

#[tauri::command]
fn play_track(
    file_path: String,
    next_file_path: Option<String>,
    playback: State<'_, Mutex<PlaybackState>>,
    library: State<'_, Mutex<LibraryDatabase>>,
    media_controls: State<'_, MediaControls>,
) -> Result<PlaybackStatus, String> {
    let status = {
        let mut playback = playback
            .lock()
            .map_err(|_| "Playback state is unavailable.".to_owned())?;

        match playback.play_with_next(&file_path, next_file_path.as_deref()) {
            Ok(status) => status,
            Err(error) => {
                if playback.current_path.is_none() {
                    media_controls.update_track(None, false);
                }
                return Err(error);
            }
        }
    };
    publish_media_track(&file_path, &library, &media_controls, status.is_playing);
    Ok(status)
}

fn publish_media_track(
    file_path: &str,
    library: &Mutex<LibraryDatabase>,
    media_controls: &MediaControls,
    playing: bool,
) {
    let track = library.lock().ok().and_then(|library| {
        let track = library.track_by_id(file_path).ok().flatten()?;
        Some(MediaTrack::for_library_track(&track, &library))
    });
    #[cfg(target_os = "windows")]
    let track = Some(track.unwrap_or_else(|| {
        MediaTrack {
            title: Path::new(file_path)
                .file_stem()
                .and_then(|stem| stem.to_str())
                .unwrap_or(file_path)
                .to_owned(),
            ..MediaTrack::default()
        }
    }));
    media_controls.update_track(track, playing);
}

#[tauri::command]
fn stage_gapless_track(
    expected_file_path: String,
    next_file_path: Option<String>,
    playback: State<'_, Mutex<PlaybackState>>,
) -> Result<(), String> {
    let playback = playback
        .lock()
        .map_err(|_| "Playback state is unavailable.")?;
    if playback.current_path.as_deref() == Some(expected_file_path.as_str()) {
        playback
            .gapless
            .stage(&expected_file_path, next_file_path.as_deref());
    }
    Ok(())
}

#[tauri::command]
fn pause_playback(
    playback: State<'_, Mutex<PlaybackState>>,
    media_controls: State<'_, MediaControls>,
) -> Result<PlaybackStatus, String> {
    let mut playback = playback
        .lock()
        .map_err(|_| "Playback state is unavailable.".to_owned())?;

    let status = playback.pause()?;
    media_controls.update_playback(
        status.is_playing,
        status.position_seconds as u64,
        status.volume,
    );

    Ok(status)
}

#[tauri::command]
fn resume_playback(
    playback: State<'_, Mutex<PlaybackState>>,
    media_controls: State<'_, MediaControls>,
) -> Result<PlaybackStatus, String> {
    let mut playback = playback
        .lock()
        .map_err(|_| "Playback state is unavailable.".to_owned())?;

    let status = playback.resume()?;
    media_controls.update_playback(
        status.is_playing,
        status.position_seconds as u64,
        status.volume,
    );

    Ok(status)
}

#[tauri::command]
fn get_playback_status(
    playback: State<'_, Mutex<PlaybackState>>,
    library: State<'_, Mutex<LibraryDatabase>>,
    media_controls: State<'_, MediaControls>,
) -> Result<PlaybackStatus, String> {
    let mut playback = playback
        .lock()
        .map_err(|_| "Playback state is unavailable.".to_owned())?;

    let previous = playback.current_path.clone();
    playback.refresh()?;
    let status = playback.status();
    drop(playback);
    if status.file_path != previous {
        if let Some(path) = &status.file_path {
            publish_media_track(path, &library, &media_controls, status.is_playing);
        }
    }
    media_controls.update_playback(
        status.is_playing,
        status.position_seconds as u64,
        status.volume,
    );

    Ok(status)
}

#[tauri::command]
fn seek_playback(
    position_seconds: f64,
    expected_file_path: String,
    playback: State<'_, Mutex<PlaybackState>>,
    media_controls: State<'_, MediaControls>,
) -> Result<PlaybackStatus, String> {
    let mut playback = playback
        .lock()
        .map_err(|_| "Playback state is unavailable.".to_owned())?;

    let status = playback.seek(position_seconds, &expected_file_path)?;
    media_controls.update_playback(
        status.is_playing,
        status.position_seconds as u64,
        status.volume,
    );

    Ok(status)
}

#[tauri::command]
fn set_playback_volume(
    volume: f64,
    playback: State<'_, Mutex<PlaybackState>>,
    media_controls: State<'_, MediaControls>,
) -> Result<PlaybackStatus, String> {
    let mut playback = playback
        .lock()
        .map_err(|_| "Playback state is unavailable.".to_owned())?;

    let status = playback.set_volume(volume)?;
    media_controls.update_playback(
        status.is_playing,
        status.position_seconds as u64,
        status.volume,
    );

    Ok(status)
}

impl PlaybackState {
    #[cfg(test)]
    fn play(&mut self, file_path: &str) -> Result<PlaybackStatus, String> {
        self.play_with_next(file_path, None)
    }

    fn play_with_next(
        &mut self,
        file_path: &str,
        next: Option<&str>,
    ) -> Result<PlaybackStatus, String> {
        let path = PathBuf::from(file_path);

        if !path.exists() {
            return Err("Selected track no longer exists.".to_owned());
        }

        if !path.is_file() {
            return Err("Selected track is not a file.".to_owned());
        }

        let uri = gst::glib::filename_to_uri(&path, None)
            .map_err(|error| format!("Could not prepare track for playback: {error}"))?;

        let result = {
            let playbin = self.playbin()?.clone();
            set_gst_state(&playbin, gst::State::Null)?;
            self.gapless.reset();
            self.reset_stream_tracking();
            drain_playback_bus(&playbin);
            playbin.set_property("uri", uri.as_str());
            self.gapless.stage(file_path, next);
            set_gst_state(&playbin, gst::State::Playing)
                .and_then(|()| self.wait_for_playback_start(&playbin))
        };
        self.end_observation = None;
        if let Err(error) = result {
            if let Some(playbin) = &self.playbin {
                let _ = set_gst_state(playbin, gst::State::Null);
                drain_playback_bus(playbin);
            }
            self.current_path = None;
            self.is_playing = false;
            self.has_ended = false;
            self.reset_stream_tracking();
            self.gapless.reset();
            return Err(error);
        }

        self.current_path = Some(file_path.to_owned());
        self.is_playing = true;
        self.has_ended = false;

        Ok(self.status())
    }

    fn pause(&mut self) -> Result<PlaybackStatus, String> {
        if let Some(playbin) = self.playbin.clone() {
            set_gst_state(&playbin, gst::State::Paused)?;
            self.consume_pending_playback_events(&playbin)?;
            self.is_playing = false;
            self.end_observation = None;
        }

        Ok(self.status())
    }

    fn resume(&mut self) -> Result<PlaybackStatus, String> {
        let Some(playbin) = self.playbin.clone() else {
            return Ok(self.status());
        };

        self.consume_pending_playback_events(&playbin)?;
        set_gst_state(&playbin, gst::State::Playing)?;
        self.is_playing = self.current_path.is_some();
        self.has_ended = false;
        self.end_observation = None;

        Ok(self.status())
    }

    fn refresh(&mut self) -> Result<(), String> {
        let Some(playbin) = self.playbin.clone() else {
            return Ok(());
        };

        if let Err(error) = self.consume_pending_playback_events(&playbin) {
            self.is_playing = false;
            self.pending_eos = false;
            self.end_observation = None;
            self.gapless.reset();
            return Err(error);
        }
        if self.is_playing {
            // Some sinks can stall at the decoded endpoint without posting EOS.
            // Use the native clock, never the player's rounded time display.
            let timing = if self.pending_eos {
                None
            } else {
                let (_, state, pending) = playbin.state(gst::ClockTime::ZERO);
                if state == gst::State::Playing && pending == gst::State::VoidPending {
                    playbin
                        .query_position::<gst::ClockTime>()
                        .zip(playbin.query_duration::<gst::ClockTime>())
                } else {
                    None
                }
            };
            if self.pending_eos
                || confirmed_stalled_playback_end(&mut self.end_observation, timing, Instant::now())
            {
                self.is_playing = false;
                self.has_ended = true;
                self.pending_eos = false;
                self.end_observation = None;
                self.gapless.reset();
                let _ = set_gst_state(&playbin, gst::State::Paused);
            }
        }

        Ok(())
    }

    fn reset_stream_tracking(&mut self) {
        self.stream_started = false;
        self.stream_changed = false;
        self.stream_group = None;
        self.pending_eos = false;
    }

    fn consume_pending_playback_events(&mut self, playbin: &gst::Element) -> Result<(), String> {
        while self.consume_playback_event(playbin, gst::ClockTime::ZERO)? {}
        // A preloaded URI can change before the sink starts the next stream.
        if self.stream_changed {
            if let Some(path) = self.gapless.take_started_track(playbin) {
                self.stream_changed = false;
                self.current_path = Some(path);
                self.has_ended = false;
                self.end_observation = None;
            }
        }
        Ok(())
    }

    fn wait_for_playback_start(&mut self, playbin: &gst::Element) -> Result<(), String> {
        let deadline = Instant::now() + Duration::from_millis(150);
        while !self.pending_eos {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero()
                || !self.consume_playback_event(
                    playbin,
                    gst::ClockTime::from_nseconds(remaining.as_nanos() as u64),
                )?
            {
                break;
            }
        }
        Ok(())
    }

    fn consume_playback_event(
        &mut self,
        playbin: &gst::Element,
        timeout: gst::ClockTime,
    ) -> Result<bool, String> {
        match poll_playback_event(playbin, timeout)? {
            None => return Ok(false),
            Some(PlaybackBusEvent::Ended) => self.pending_eos = true,
            Some(PlaybackBusEvent::StreamStarted(group)) => {
                self.stream_changed |=
                    self.stream_started && (group.is_none() || group != self.stream_group);
                self.stream_started = true;
                self.stream_group = group;
            }
        }
        Ok(true)
    }

    fn seek(
        &mut self,
        position_seconds: f64,
        expected_file_path: &str,
    ) -> Result<PlaybackStatus, String> {
        if !position_seconds.is_finite() {
            return Err("Seek position must be a finite number.".to_owned());
        }

        if let Some(playbin) = self.playbin.clone() {
            self.consume_pending_playback_events(&playbin)?;
        }
        ensure_seek_track_matches(self.current_path.as_deref(), expected_file_path)?;

        let Some(playbin) = self.playbin.as_ref() else {
            return Err("Playback is not initialized for seeking.".to_owned());
        };

        let Some(duration) = playbin
            .query_duration::<gst::ClockTime>()
            .filter(|duration| *duration > gst::ClockTime::ZERO)
        else {
            return Err("Could not determine the current track duration for seeking.".to_owned());
        };
        let clamped_position_seconds = position_seconds.clamp(0.0, duration.seconds_f64());
        let seek_position = gst::ClockTime::try_from_seconds_f64(clamped_position_seconds)
            .map_err(|error| format!("Could not prepare seek position: {error}"))?;

        playbin
            .seek_simple(
                gst::SeekFlags::FLUSH | gst::SeekFlags::KEY_UNIT,
                seek_position,
            )
            .map_err(|error| format!("Could not seek track: {error}"))?;
        self.has_ended = false;
        self.pending_eos = false;
        self.end_observation = None;

        // A flushing seek is accepted before the pipeline necessarily exposes
        // its new clock position. Report the accepted target instead of a
        // transient zero/stale query from that hand-off window.
        Ok(status_with_accepted_seek_position(
            self.status(),
            clamped_position_seconds,
        ))
    }

    fn set_volume(&mut self, volume: f64) -> Result<PlaybackStatus, String> {
        let volume = volume.clamp(0.0, 1.0);

        if let Some(playbin) = self.playbin.as_ref() {
            playbin.set_property("volume", volume);
        }

        Ok(self.status())
    }

    fn shutdown(&mut self) {
        self.gapless.reset();
        if let Some(playbin) = self.playbin.take() {
            let _ = set_gst_state(&playbin, gst::State::Null);
            drain_playback_bus(&playbin);
        }

        self.current_path = None;
        self.is_playing = false;
        self.has_ended = false;
        self.reset_stream_tracking();
        self.end_observation = None;
    }

    fn playbin(&mut self) -> Result<&gst::Element, String> {
        if self.playbin.is_none() {
            gst::init().map_err(|error| format!("Could not initialize GStreamer: {error}"))?;

            let playbin = gst::ElementFactory::make_with_name("playbin", Some("cassette-playbin"))
                .map_err(|_| {
                    "GStreamer playbin is unavailable. Check that GStreamer plugins are installed."
                        .to_owned()
                })?;

            self.gapless.connect(&playbin);
            self.playbin = Some(playbin);
        }

        self.playbin
            .as_ref()
            .ok_or_else(|| "Playback backend is unavailable.".to_owned())
    }

    fn status(&self) -> PlaybackStatus {
        let (position_seconds, duration_seconds, volume) = self
            .playbin
            .as_ref()
            .map(playback_details)
            .unwrap_or((0.0, None, 1.0));

        PlaybackStatus {
            file_path: self.current_path.clone(),
            is_playing: self.is_playing,
            has_ended: self.has_ended,
            position_seconds,
            duration_seconds,
            volume,
        }
    }
}

fn ensure_seek_track_matches(
    current_file_path: Option<&str>,
    expected_file_path: &str,
) -> Result<(), String> {
    if current_file_path == Some(expected_file_path) {
        Ok(())
    } else {
        Err("The current track changed before the seek could be applied.".to_owned())
    }
}

fn status_with_accepted_seek_position(
    mut status: PlaybackStatus,
    position_seconds: f64,
) -> PlaybackStatus {
    status.position_seconds = position_seconds;
    status
}

#[cfg(test)]
mod playback_seek_tests {
    use super::*;

    fn status_at(position_seconds: f64) -> PlaybackStatus {
        PlaybackStatus {
            file_path: Some("/music/track.flac".to_owned()),
            is_playing: true,
            has_ended: false,
            position_seconds,
            duration_seconds: Some(60.0),
            volume: 1.0,
        }
    }

    #[test]
    fn accepted_seek_target_replaces_a_transient_zero_position() {
        let status = status_with_accepted_seek_position(status_at(0.0), 23.75);

        assert_eq!(status.position_seconds, 23.75);
    }

    #[test]
    fn seek_requires_the_track_captured_by_the_caller() {
        assert!(ensure_seek_track_matches(Some("/music/track.flac"), "/music/track.flac").is_ok());
        assert!(ensure_seek_track_matches(Some("/music/other.flac"), "/music/track.flac").is_err());
        assert!(ensure_seek_track_matches(None, "/music/track.flac").is_err());
    }

    #[test]
    fn stalled_end_requires_precise_unchanged_terminal_position() {
        let start = Instant::now();
        let duration = gst::ClockTime::from_mseconds(322_950);
        let before_end = gst::ClockTime::from_mseconds(322_000);
        let mut observation = None;
        let samples = |position| Some((position, duration));
        assert!(!confirmed_stalled_playback_end(
            &mut observation,
            samples(before_end),
            start
        ));
        assert!(
            observation.is_none(),
            "Matching displayed seconds is not EOF"
        );

        assert!(!confirmed_stalled_playback_end(
            &mut observation,
            samples(duration),
            start
        ));
        assert!(!confirmed_stalled_playback_end(
            &mut observation,
            samples(duration),
            start + Duration::from_secs(1)
        ));
        let moved_position = gst::ClockTime::from_mseconds(322_951);
        assert!(!confirmed_stalled_playback_end(
            &mut observation,
            samples(moved_position),
            start + Duration::from_secs(2)
        ));
        assert!(confirmed_stalled_playback_end(
            &mut observation,
            samples(moved_position),
            start + Duration::from_secs(4)
        ));
        assert!(!confirmed_stalled_playback_end(
            &mut observation,
            None,
            start + Duration::from_secs(5)
        ));
        assert!(observation.is_none());
    }

    #[test]
    fn quick_flac_completes_after_starting_and_replays() {
        use base64::{engine::general_purpose::STANDARD, Engine};

        gst::init().expect("initialize synthetic playback");
        let mut fixture = tempfile::Builder::new().suffix(".flac").tempfile().unwrap();
        fixture
            .write_all(
                &STANDARD
                    .decode(include_str!("../test-fixtures/tag-edit-tone.flac.base64").trim())
                    .unwrap(),
            )
            .unwrap();
        let file = fixture.into_temp_path();
        let playbin = gst::ElementFactory::make("playbin").build().unwrap();
        let sink = gst::ElementFactory::make("fakesink")
            .property("sync", false)
            .build()
            .unwrap();
        playbin.set_property("audio-sink", &sink);
        let mut playback = PlaybackState {
            playbin: Some(playbin),
            ..PlaybackState::default()
        };

        for _ in 0..2 {
            playback
                .play(file.to_str().unwrap())
                .expect("start synthetic FLAC");
            let deadline = Instant::now() + Duration::from_millis(1500);
            while !playback.has_ended && Instant::now() < deadline {
                playback.refresh().expect("refresh synthetic playback");
                std::thread::sleep(Duration::from_millis(10));
            }
            if !playback.has_ended {
                playback.shutdown();
                panic!("The actual end-of-stream signal was lost");
            }
            assert!(!playback.status().is_playing);
        }
        playback.shutdown();
    }

    #[test]
    fn gapless_tracks_change_when_the_new_audio_starts() {
        fn write_wave(path: &Path, samples: u32) {
            let data_size = 2 * samples;
            let mut file = fs::File::create(path).unwrap();
            for part in [
                b"RIFF".as_slice(),
                &(36 + data_size).to_le_bytes(),
                b"WAVEfmt \x10\x00\x00\x00\x01\x00\x01\x00",
                &8000_u32.to_le_bytes(),
                &16000_u32.to_le_bytes(),
                b"\x02\x00\x10\x00data",
                &data_size.to_le_bytes(),
            ] {
                file.write_all(part).unwrap();
            }
            file.write_all(&vec![0; data_size as usize]).unwrap();
        }

        gst::init().unwrap();
        let directory = tempfile::tempdir().unwrap();
        let first = directory.path().join("first.wav");
        let second = directory.path().join("second.wav");
        let third = directory.path().join("third.wav");
        write_wave(&first, 16_000);
        write_wave(&second, 20_800);
        write_wave(&third, 14_400);
        let mut playback = PlaybackState::default();
        let playbin = playback.playbin().unwrap().clone();
        let sink = gst::ElementFactory::make("fakesink")
            .property("sync", true)
            .build()
            .unwrap();
        playbin.set_property("audio-sink", sink);
        let started_at = Instant::now();
        playback
            .play_with_next(first.to_str().unwrap(), second.to_str())
            .unwrap();

        let result = (|| -> Result<(), String> {
            let deadline = started_at + Duration::from_secs(8);
            for (previous, next, earliest, duration) in
                [(&first, &second, 1.6, 2.6), (&second, &third, 4.15, 1.8)]
            {
                while playback.current_path.as_deref() == previous.to_str()
                    && Instant::now() < deadline
                {
                    playback.refresh()?;
                    std::thread::sleep(Duration::from_millis(20));
                }
                let status = playback.status();
                let elapsed = started_at.elapsed().as_secs_f64();
                if status.file_path.as_deref() != next.to_str()
                    || !status.is_playing
                    || status.has_ended
                    || elapsed < earliest
                    || status.position_seconds >= 0.4
                    || !status
                        .duration_seconds
                        .is_some_and(|value| (value - duration).abs() < 0.03)
                {
                    return Err(format!(
                        "The handoff to {} reported another stream's timing at {elapsed:.3}s: {status:?}",
                        next.display()
                    ));
                }
                if next == &second {
                    playback
                        .gapless
                        .stage(second.to_str().unwrap(), third.to_str());
                }
            }
            Ok(())
        })();
        playback.shutdown();
        result.unwrap();
    }
}

#[cfg(target_os = "linux")]
impl VideoPlaybackState {
    fn play(
        &mut self,
        video: &VideoEntry,
        start_position_seconds: Option<f64>,
    ) -> Result<VideoPlaybackStatus, String> {
        let path = PathBuf::from(&video.file_path);

        if !path.exists() {
            return Err("Selected video no longer exists.".to_owned());
        }

        if !path.is_file() {
            return Err("Selected video is not a file.".to_owned());
        }

        self.stop_process();
        self.last_error = None;

        ensure_mpv_available(&video.file_path)?;

        let ipc_path = mpv_ipc_path();
        let log_path = mpv_log_path();
        let _ = fs::remove_file(&ipc_path);
        let _ = fs::remove_file(&log_path);
        let start_position = start_position_seconds.unwrap_or(0.0).max(0.0);
        let title = video_window_title(video);
        let mut command = Command::new("mpv");
        command
            .arg("--force-window=yes")
            .arg("--keep-open=yes")
            .arg("--input-terminal=no")
            .arg("--no-terminal")
            .arg(format!("--input-ipc-server={}", ipc_path.to_string_lossy()))
            .arg(format!("--log-file={}", log_path.to_string_lossy()))
            .arg(format!("--title={title}"))
            .arg("--autofit=1280x720")
            .arg("--autofit-smaller=960x540")
            .arg("--geometry=50%:50%")
            .arg(format!("--start={start_position:.3}"))
            .arg(format!(
                "--volume={}",
                (self.volume_or_default() * 100.0).round()
            ))
            .arg(&video.file_path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());

        let mut child = command.spawn().map_err(|error| {
            video_playback_error(
                "mpv",
                &video.file_path,
                &format!("Could not start mpv: {error}"),
            )
        })?;

        wait_for_mpv_ipc(&mut child, &ipc_path, &log_path, &video.file_path)?;

        self.child = Some(child);
        self.ipc_path = Some(ipc_path);
        self.log_path = Some(log_path);
        self.current_video_id = Some(video.id.clone());
        self.current_path = Some(video.file_path.clone());
        self.is_playing = true;
        self.has_ended = false;
        self.position_seconds = start_position.floor() as u64;
        self.duration_seconds = video.duration_seconds.map(u64::from);
        self.has_video_window = true;
        self.is_fullscreen = false;
        self.update_from_mpv()?;

        Ok(self.status())
    }

    fn pause(&mut self) -> Result<VideoPlaybackStatus, String> {
        if self.child.is_some() {
            self.mpv_command(serde_json::json!(["set_property", "pause", true]))?;
            self.is_playing = false;
            self.update_from_mpv()?;
        }

        Ok(self.status())
    }

    fn resume(&mut self) -> Result<VideoPlaybackStatus, String> {
        if self.child.is_some() {
            self.mpv_command(serde_json::json!(["set_property", "pause", false]))?;
            self.is_playing = self.current_path.is_some();
            self.has_ended = false;
            self.update_from_mpv()?;
        }

        Ok(self.status())
    }

    fn stop(&mut self) -> Result<VideoPlaybackStatus, String> {
        self.stop_process();
        self.clear_active_video(false);

        Ok(self.status())
    }

    fn refresh(&mut self) -> Option<VideoProgressSnapshot> {
        if self.child.is_none() {
            return None;
        }

        if self.process_has_exited() {
            let snapshot = self.progress_snapshot();
            self.clear_active_video(false);
            return snapshot;
        }

        if let Err(error) = self.update_from_mpv() {
            self.last_error = Some(error);
        }

        None
    }

    fn seek(&mut self, position_seconds: f64) -> Result<VideoPlaybackStatus, String> {
        if !position_seconds.is_finite() || self.current_path.is_none() {
            return Ok(self.status());
        }

        if self.child.is_none() {
            return Ok(self.status());
        }
        let duration = self
            .duration_seconds
            .map(|duration| duration as f64)
            .filter(|duration| *duration > 0.0)
            .unwrap_or(position_seconds.max(0.0));
        let clamped_position_seconds = position_seconds.clamp(0.0, duration);
        self.mpv_command(serde_json::json!([
            "seek",
            clamped_position_seconds,
            "absolute",
            "exact"
        ]))?;
        self.has_ended = false;
        self.position_seconds = clamped_position_seconds.floor() as u64;
        self.update_from_mpv()?;

        Ok(self.status())
    }

    fn set_volume(&mut self, volume: f64) -> Result<VideoPlaybackStatus, String> {
        let volume = volume.clamp(0.0, 1.0);
        self.volume = volume;

        if self.child.is_some() {
            self.mpv_command(serde_json::json!([
                "set_property",
                "volume",
                volume * 100.0
            ]))?;
            self.update_from_mpv()?;
        }

        Ok(self.status())
    }

    fn bring_to_front(&mut self) -> Result<VideoPlaybackStatus, String> {
        if self.child.is_some() {
            let _ = self.mpv_command(serde_json::json!([
                "set_property",
                "window-minimized",
                false
            ]));
            let _ = self.mpv_command(serde_json::json!(["set_property", "ontop", true]));
            let _ = self.mpv_command(serde_json::json!(["set_property", "ontop", false]));
            self.update_from_mpv()?;
        }

        Ok(self.status())
    }

    fn toggle_fullscreen(&mut self) -> Result<VideoPlaybackStatus, String> {
        if self.child.is_some() {
            let next_fullscreen = !self.is_fullscreen;
            self.mpv_command(serde_json::json!([
                "set_property",
                "fullscreen",
                next_fullscreen
            ]))?;
            self.is_fullscreen = next_fullscreen;
            self.update_from_mpv()?;
        }

        Ok(self.status())
    }

    fn update_from_mpv(&mut self) -> Result<(), String> {
        if self.process_has_exited() {
            return Ok(());
        }

        let pause = self
            .mpv_get_property("pause")
            .ok()
            .and_then(|value| value.as_bool())
            .unwrap_or(!self.is_playing);
        let eof_reached = self
            .mpv_get_property("eof-reached")
            .ok()
            .and_then(|value| value.as_bool())
            .unwrap_or(false);

        if let Some(position) = self
            .mpv_get_property("time-pos")
            .ok()
            .and_then(|value| value.as_f64())
            .filter(|value| value.is_finite() && *value >= 0.0)
        {
            self.position_seconds = position.floor() as u64;
        }

        if let Some(duration) = self
            .mpv_get_property("duration")
            .ok()
            .and_then(|value| value.as_f64())
            .filter(|value| value.is_finite() && *value > 0.0)
        {
            self.duration_seconds = Some(duration.round() as u64);
        }

        if let Some(volume) = self
            .mpv_get_property("volume")
            .ok()
            .and_then(|value| value.as_f64())
            .filter(|value| value.is_finite())
        {
            self.volume = (volume / 100.0).clamp(0.0, 1.0);
        }

        if let Some(fullscreen) = self
            .mpv_get_property("fullscreen")
            .ok()
            .and_then(|value| value.as_bool())
        {
            self.is_fullscreen = fullscreen;
        }

        self.has_ended = eof_reached;
        self.is_playing = self.current_path.is_some() && !pause && !eof_reached;
        self.has_video_window = self.current_path.is_some() && self.child.is_some();
        self.last_error = None;

        Ok(())
    }

    fn mpv_get_property(&mut self, property: &str) -> Result<serde_json::Value, String> {
        self.mpv_command(serde_json::json!(["get_property", property]))
    }

    #[cfg(unix)]
    fn mpv_command(&mut self, command: serde_json::Value) -> Result<serde_json::Value, String> {
        let Some(ipc_path) = self.ipc_path.as_ref() else {
            return Err("mpv IPC is not available.".to_owned());
        };
        let file_path = self.current_path.as_deref().unwrap_or("unknown video");
        self.request_id = self.request_id.wrapping_add(1).max(1);
        let request_id = self.request_id;
        let mut stream = UnixStream::connect(ipc_path).map_err(|error| {
            video_playback_error(
                "mpv",
                file_path,
                &format!("Could not connect to mpv IPC: {error}"),
            )
        })?;
        stream
            .set_read_timeout(Some(Duration::from_millis(1200)))
            .ok();
        stream
            .set_write_timeout(Some(Duration::from_millis(1200)))
            .ok();
        let request = serde_json::json!({
            "command": command,
            "request_id": request_id,
        });
        writeln!(stream, "{request}").map_err(|error| {
            video_playback_error(
                "mpv",
                file_path,
                &format!("Could not send mpv command: {error}"),
            )
        })?;

        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        loop {
            line.clear();
            let bytes = reader.read_line(&mut line).map_err(|error| {
                video_playback_error(
                    "mpv",
                    file_path,
                    &format!("Could not read mpv response: {error}"),
                )
            })?;

            if bytes == 0 {
                return Err(video_playback_error(
                    "mpv",
                    file_path,
                    "mpv closed the IPC connection.",
                ));
            }

            let response = serde_json::from_str::<serde_json::Value>(&line).map_err(|error| {
                video_playback_error(
                    "mpv",
                    file_path,
                    &format!("Could not parse mpv response: {error}"),
                )
            })?;

            if response
                .get("request_id")
                .and_then(serde_json::Value::as_u64)
                != Some(request_id)
            {
                continue;
            }

            let error = response
                .get("error")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("unknown");

            if error != "success" {
                return Err(video_playback_error(
                    "mpv",
                    file_path,
                    &format!("mpv command failed: {error}"),
                ));
            }

            return Ok(response
                .get("data")
                .cloned()
                .unwrap_or(serde_json::Value::Null));
        }
    }

    #[cfg(not(unix))]
    fn mpv_command(&mut self, _command: serde_json::Value) -> Result<serde_json::Value, String> {
        Err(
            "Cassette video playback through mpv IPC is only implemented on Unix-like systems."
                .to_owned(),
        )
    }

    fn process_has_exited(&mut self) -> bool {
        match self
            .child
            .as_mut()
            .and_then(|child| child.try_wait().ok())
            .flatten()
        {
            Some(_) => true,
            None => false,
        }
    }

    fn progress_snapshot(&self) -> Option<VideoProgressSnapshot> {
        self.current_video_id
            .as_ref()
            .map(|video_id| VideoProgressSnapshot {
                video_id: video_id.clone(),
                position_seconds: self.position_seconds,
                has_ended: self.has_ended,
            })
    }

    fn stop_process(&mut self) {
        if self.child.is_some() {
            let _ = self.mpv_command(serde_json::json!(["quit"]));
        }

        if let Some(mut child) = self.child.take() {
            for _ in 0..20 {
                if child.try_wait().ok().flatten().is_some() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(25));
            }

            if child.try_wait().ok().flatten().is_none() {
                let _ = child.kill();
                let _ = child.wait();
            }
        }

        self.cleanup_mpv_files();
    }

    fn cleanup_mpv_files(&mut self) {
        if let Some(path) = self.ipc_path.take() {
            let _ = fs::remove_file(path);
        }

        if let Some(path) = self.log_path.take() {
            let _ = fs::remove_file(path);
        }
    }

    fn clear_active_video(&mut self, has_ended: bool) {
        self.current_video_id = None;
        self.current_path = None;
        self.is_playing = false;
        self.has_ended = has_ended;
        self.position_seconds = 0;
        self.duration_seconds = None;
        self.has_video_window = false;
        self.is_fullscreen = false;
        self.last_error = None;
    }

    fn volume_or_default(&self) -> f64 {
        if self.volume > 0.0 {
            self.volume
        } else {
            1.0
        }
    }

    fn status(&self) -> VideoPlaybackStatus {
        VideoPlaybackStatus {
            video_id: self.current_video_id.clone(),
            file_path: self.current_path.clone(),
            is_playing: self.is_playing,
            has_ended: self.has_ended,
            position_seconds: self.position_seconds,
            duration_seconds: self.duration_seconds,
            volume: self.volume_or_default(),
            has_video_window: self.has_video_window,
            is_fullscreen: self.is_fullscreen,
            backend: "mpv".to_owned(),
            error: self.last_error.clone(),
        }
    }
}

#[cfg(not(target_os = "linux"))]
impl VideoPlaybackState {
    fn play(
        &mut self,
        _video: &VideoEntry,
        _start_position_seconds: Option<f64>,
    ) -> Result<VideoPlaybackStatus, String> {
        Err(
            "Cassette-controlled video playback is available only on Linux in Cassette 0.1.0-beta.13."
                .to_owned(),
        )
    }

    fn pause(&mut self) -> Result<VideoPlaybackStatus, String> {
        Ok(self.status())
    }

    fn resume(&mut self) -> Result<VideoPlaybackStatus, String> {
        Ok(self.status())
    }

    fn stop(&mut self) -> Result<VideoPlaybackStatus, String> {
        self.clear_active_video(false);
        Ok(self.status())
    }

    fn refresh(&mut self) -> Option<VideoProgressSnapshot> {
        None
    }

    fn seek(&mut self, _position_seconds: f64) -> Result<VideoPlaybackStatus, String> {
        Ok(self.status())
    }

    fn set_volume(&mut self, volume: f64) -> Result<VideoPlaybackStatus, String> {
        self.volume = volume.clamp(0.0, 1.0);
        Ok(self.status())
    }

    fn bring_to_front(&mut self) -> Result<VideoPlaybackStatus, String> {
        Err(
            "Cassette-controlled video playback is available only on Linux in Cassette 0.1.0-beta.13."
                .to_owned(),
        )
    }

    fn toggle_fullscreen(&mut self) -> Result<VideoPlaybackStatus, String> {
        Err(
            "Cassette-controlled video playback is available only on Linux in Cassette 0.1.0-beta.13."
                .to_owned(),
        )
    }

    fn progress_snapshot(&self) -> Option<VideoProgressSnapshot> {
        None
    }

    fn stop_process(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }

    fn clear_active_video(&mut self, has_ended: bool) {
        self.current_video_id = None;
        self.current_path = None;
        self.is_playing = false;
        self.has_ended = has_ended;
        self.position_seconds = 0;
        self.duration_seconds = None;
        self.has_video_window = false;
        self.is_fullscreen = false;
        self.last_error = None;
    }

    fn volume_or_default(&self) -> f64 {
        if self.volume > 0.0 {
            self.volume
        } else {
            1.0
        }
    }

    fn status(&self) -> VideoPlaybackStatus {
        VideoPlaybackStatus {
            video_id: self.current_video_id.clone(),
            file_path: self.current_path.clone(),
            is_playing: self.is_playing,
            has_ended: self.has_ended,
            position_seconds: self.position_seconds,
            duration_seconds: self.duration_seconds,
            volume: self.volume_or_default(),
            has_video_window: self.has_video_window,
            is_fullscreen: self.is_fullscreen,
            backend: "unavailable".to_owned(),
            error: Some(
                "Cassette-controlled video playback is available only on Linux in Cassette 0.1.0-beta.13."
                    .to_owned(),
            ),
        }
    }
}

fn video_window_title(video: &VideoEntry) -> String {
    let artist = video
        .artist
        .as_deref()
        .map(str::trim)
        .filter(|artist| !artist.is_empty())
        .unwrap_or("Unknown Artist");

    format!("Cassette — {artist} - {}", video.title)
}

fn save_active_video_progress(
    video_playback: &State<'_, Mutex<VideoPlaybackState>>,
    library: &State<'_, Mutex<LibraryDatabase>>,
    reset_finished: bool,
) -> Result<(), String> {
    let snapshot = {
        let mut video_playback = video_playback
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        video_playback.refresh();
        video_playback.progress_snapshot()
    };

    let Some(snapshot) = snapshot else {
        return Ok(());
    };

    save_video_progress_snapshot_with_reset(library, &snapshot, reset_finished)
}

fn save_video_progress_snapshot(
    library: &State<'_, Mutex<LibraryDatabase>>,
    snapshot: &VideoProgressSnapshot,
) -> Result<(), String> {
    save_video_progress_snapshot_with_reset(library, snapshot, false)
}

fn save_video_progress_snapshot_with_reset(
    library: &State<'_, Mutex<LibraryDatabase>>,
    snapshot: &VideoProgressSnapshot,
    reset_finished: bool,
) -> Result<(), String> {
    let library = library
        .lock()
        .map_err(|_| "Library cache is unavailable.".to_owned())?;
    let position = if snapshot.has_ended && reset_finished {
        0
    } else {
        u32::try_from(snapshot.position_seconds).unwrap_or(u32::MAX)
    };
    library.update_video_progress(&snapshot.video_id, position, false)?;

    Ok(())
}

fn cleanup_playback_for_exit(app: &AppHandle) {
    if let (Some(video_playback), Some(library)) = (
        app.try_state::<Mutex<VideoPlaybackState>>(),
        app.try_state::<Mutex<LibraryDatabase>>(),
    ) {
        let _ = save_active_video_progress(&video_playback, &library, false);
    }

    if let Some(video_playback) = app.try_state::<Mutex<VideoPlaybackState>>() {
        let mut video_playback = video_playback
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        video_playback.stop_process();
        video_playback.clear_active_video(false);
    }

    if let Some(playback) = app.try_state::<Mutex<PlaybackState>>() {
        let mut playback = playback
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        playback.shutdown();
    }

    #[cfg(target_os = "windows")]
    if let Some(controls) = app.try_state::<MediaControls>() {
        controls.update_track(None, false);
    }
}

#[cfg(target_os = "linux")]
fn mpv_ipc_path() -> PathBuf {
    std::env::temp_dir().join(format!("cassette-mpv-{}.sock", unique_timestamp_nanos()))
}

#[cfg(target_os = "linux")]
fn mpv_log_path() -> PathBuf {
    std::env::temp_dir().join(format!("cassette-mpv-{}.log", unique_timestamp_nanos()))
}

#[cfg(target_os = "linux")]
fn ensure_mpv_available(file_path: &str) -> Result<(), String> {
    match Command::new("mpv")
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
    {
        Ok(status) if status.success() => Ok(()),
        Ok(status) => Err(video_playback_error(
            "mpv",
            file_path,
            &format!("mpv --version exited with status {status}."),
        )),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Err(video_playback_error(
            "mpv",
            file_path,
            "Cassette video engine requires mpv on Linux.\nInstall with: sudo dnf install mpv",
        )),
        Err(error) => Err(video_playback_error(
            "mpv",
            file_path,
            &format!("Could not run mpv: {error}"),
        )),
    }
}

#[cfg(target_os = "linux")]
fn wait_for_mpv_ipc(
    child: &mut Child,
    ipc_path: &Path,
    log_path: &Path,
    file_path: &str,
) -> Result<(), String> {
    for _ in 0..80 {
        if ipc_path.exists() {
            return Ok(());
        }

        if let Ok(Some(status)) = child.try_wait() {
            let log = read_mpv_log(log_path);
            let detail = if log.is_empty() {
                format!("mpv exited before playback became controllable with status {status}.")
            } else {
                format!("mpv exited before playback became controllable with status {status}.\nmpv log:\n{log}")
            };

            return Err(video_playback_error("mpv", file_path, &detail));
        }

        std::thread::sleep(Duration::from_millis(50));
    }

    let _ = child.kill();
    let _ = child.wait();

    Err(video_playback_error(
        "mpv",
        file_path,
        "mpv started, but its control socket did not become available.",
    ))
}

#[cfg(target_os = "linux")]
fn read_mpv_log(log_path: &Path) -> String {
    fs::read_to_string(log_path)
        .unwrap_or_default()
        .lines()
        .rev()
        .take(20)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect::<Vec<_>>()
        .join("\n")
}

fn playback_details(playbin: &gst::Element) -> (f64, Option<f64>, f64) {
    let position_seconds = playbin
        .query_position::<gst::ClockTime>()
        .map(gst::ClockTime::seconds_f64)
        .unwrap_or(0.0);
    let duration_seconds = playbin
        .query_duration::<gst::ClockTime>()
        .map(gst::ClockTime::seconds_f64)
        .filter(|duration| *duration > 0.0);
    let volume = playbin.property::<f64>("volume").clamp(0.0, 1.0);

    (position_seconds, duration_seconds, volume)
}

fn drain_playback_bus(playbin: &gst::Element) {
    let Some(bus) = playbin.bus() else {
        return;
    };

    while bus.pop().is_some() {}
}

fn set_gst_state(playbin: &gst::Element, state: gst::State) -> Result<(), String> {
    playbin
        .set_state(state)
        .map(|_| ())
        .map_err(|error| format!("Playback failed: {error}"))
}

#[cfg(any(target_os = "windows", test))]
fn wait_for_gst_state(playbin: &gst::Element, expected: gst::State) -> Result<(), String> {
    let (result, actual, _) = playbin.state(gst::ClockTime::from_seconds(10));
    result.map_err(|error| format!("Playback state transition failed: {error}"))?;
    if actual != expected {
        return Err(format!(
            "Playback did not reach {expected:?} during tag editing (current state: {actual:?})."
        ));
    }
    Ok(())
}

enum PlaybackBusEvent {
    Ended,
    StreamStarted(Option<gst::GroupId>),
}

fn poll_playback_event(
    playbin: &gst::Element,
    timeout: gst::ClockTime,
) -> Result<Option<PlaybackBusEvent>, String> {
    let Some(bus) = playbin.bus() else {
        return Ok(None);
    };

    let message_types = [
        gst::MessageType::Error,
        gst::MessageType::Eos,
        gst::MessageType::StreamStart,
    ];
    let message = if timeout == gst::ClockTime::ZERO {
        bus.pop_filtered(&message_types)
    } else {
        bus.timed_pop_filtered(timeout, &message_types)
    };
    let Some(message) = message else {
        return Ok(None);
    };

    match message.view() {
        gst::MessageView::Error(error) => Err(format!("Playback failed: {}", error.error())),
        gst::MessageView::Eos(_) => Ok(Some(PlaybackBusEvent::Ended)),
        gst::MessageView::StreamStart(event) => {
            Ok(Some(PlaybackBusEvent::StreamStarted(event.group_id())))
        }
        _ => Ok(None),
    }
}

#[cfg(target_os = "linux")]
fn video_playback_error(backend: &str, file_path: &str, detail: &str) -> String {
    let codec_info = ffprobe_video_codec_info(Path::new(file_path));
    let mut message = format!(
        "Cassette could not play this video internally.\nBackend: {backend}\nFile: {file_path}"
    );

    if let Some(container) = codec_info.container {
        message.push_str(&format!("\nContainer: {container}"));
    }

    if let Some(video_codec) = codec_info.video_codec {
        message.push_str(&format!("\nVideo codec: {video_codec}"));
    }

    if let Some(audio_codec) = codec_info.audio_codec {
        message.push_str(&format!("\nAudio codec: {audio_codec}"));
    }

    if let Some(resolution) = codec_info.resolution {
        message.push_str(&format!("\nResolution: {resolution}"));
    }

    if let Some(error) = codec_info.error {
        message.push_str(&format!("\nffprobe: {error}"));
    }

    message.push_str("\nTry Open External as a backup.");

    if !detail.trim().is_empty() {
        message.push_str(&format!("\n{backend}: {}", detail.trim()));
    }

    message
}

#[cfg(target_os = "linux")]
fn ffprobe_video_codec_info(path: &Path) -> VideoCodecInfo {
    let output = match Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-show_entries",
            "format=format_name,duration",
            "-show_entries",
            "stream=codec_type,codec_name,width,height",
            "-of",
            "json",
        ])
        .arg(path)
        .output()
    {
        Ok(output) => output,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return VideoCodecInfo {
                container: None,
                video_codec: None,
                audio_codec: None,
                resolution: None,
                duration_seconds: None,
                error: Some("ffprobe is not installed.".to_owned()),
            };
        }
        Err(error) => {
            return VideoCodecInfo {
                container: None,
                video_codec: None,
                audio_codec: None,
                resolution: None,
                duration_seconds: None,
                error: Some(format!("Could not run ffprobe: {error}")),
            };
        }
    };

    if !output.status.success() {
        return VideoCodecInfo {
            container: None,
            video_codec: None,
            audio_codec: None,
            resolution: None,
            duration_seconds: None,
            error: Some(short_command_error(&output)),
        };
    }

    let value = match serde_json::from_slice::<serde_json::Value>(&output.stdout) {
        Ok(value) => value,
        Err(error) => {
            return VideoCodecInfo {
                container: None,
                video_codec: None,
                audio_codec: None,
                resolution: None,
                duration_seconds: None,
                error: Some(format!("Could not parse ffprobe output: {error}")),
            };
        }
    };
    let container = value
        .get("format")
        .and_then(|format| format.get("format_name"))
        .and_then(|value| value.as_str())
        .map(str::to_owned);
    let duration_seconds = value
        .get("format")
        .and_then(|format| format.get("duration"))
        .and_then(|value| value.as_str())
        .and_then(|value| value.parse::<f64>().ok())
        .filter(|value| value.is_finite() && *value > 0.0)
        .map(|value| value.round() as u32);
    let streams = value
        .get("streams")
        .and_then(|value| value.as_array())
        .cloned()
        .unwrap_or_default();
    let video_stream = streams
        .iter()
        .find(|stream| stream.get("codec_type").and_then(|value| value.as_str()) == Some("video"));
    let audio_stream = streams
        .iter()
        .find(|stream| stream.get("codec_type").and_then(|value| value.as_str()) == Some("audio"));
    let video_codec = video_stream
        .and_then(|stream| stream.get("codec_name"))
        .and_then(|value| value.as_str())
        .map(str::to_owned);
    let audio_codec = audio_stream
        .and_then(|stream| stream.get("codec_name"))
        .and_then(|value| value.as_str())
        .map(str::to_owned);
    let resolution = video_stream.and_then(|stream| {
        let width = stream.get("width").and_then(|value| value.as_u64())?;
        let height = stream.get("height").and_then(|value| value.as_u64())?;

        Some(format!("{width}x{height}"))
    });

    VideoCodecInfo {
        container,
        video_codec,
        audio_codec,
        resolution,
        duration_seconds,
        error: None,
    }
}

#[cfg(not(target_os = "linux"))]
fn ffprobe_video_codec_info(_path: &Path) -> VideoCodecInfo {
    VideoCodecInfo {
        container: None,
        video_codec: None,
        audio_codec: None,
        resolution: None,
        duration_seconds: None,
        error: Some(
            "Video inspection is available only on Linux in Cassette 0.1.0-beta.13.".to_owned(),
        ),
    }
}

fn row_to_track(row: &rusqlite::Row<'_>) -> rusqlite::Result<Track> {
    Ok(Track {
        id: row.get(0)?,
        title: row.get(1)?,
        artist: row.get(2)?,
        album: row.get(3)?,
        album_artist: row.get(4)?,
        track_number: row.get(5)?,
        disc_number: row.get(6)?,
        year: row.get(7)?,
        duration_seconds: row.get(8)?,
        file_path: row.get(9)?,
        file_name: row.get(10)?,
        extension: row.get(11)?,
        modified_time: row.get(12)?,
        file_size: row.get(13)?,
        scanned_at: row.get(14)?,
        cover_art_path: row.get(15)?,
        lyrics_path: row.get(16)?,
        lyrics_kind: row.get(17)?,
        is_favorite: row.get(18)?,
        genres: parse_cached_genres(row.get(19)?),
        play_count: row.get(20)?,
        last_played_at: row.get(21)?,
    })
}

fn row_to_video(row: &rusqlite::Row<'_>) -> rusqlite::Result<VideoEntry> {
    Ok(VideoEntry {
        id: row.get(0)?,
        file_path: row.get(1)?,
        file_name: row.get(2)?,
        title: row.get(3)?,
        artist: row.get(4)?,
        video_type: row.get(5)?,
        source: row.get(6)?,
        release_or_collection: row.get(7)?,
        year: row.get(8)?,
        venue: row.get(9)?,
        city: row.get(10)?,
        country: row.get(11)?,
        description_or_notes: row.get(12)?,
        duration_seconds: row.get(13)?,
        thumbnail_path: row.get(14)?,
        last_position_seconds: row.get(15)?,
        play_count: row.get(16)?,
        last_played_at: row.get(17)?,
        created_at: row.get(18)?,
        updated_at: row.get(19)?,
    })
}

#[derive(Debug, Clone, Default)]
struct MediaTrack {
    title: String,
    artist: Option<String>,
    album: Option<String>,
    #[cfg(target_os = "linux")]
    duration_seconds: Option<u64>,
    #[cfg(any(target_os = "linux", target_os = "windows"))]
    art_path: Option<String>,
    #[cfg(target_os = "windows")]
    custom_art_path: Option<String>,
}

impl MediaTrack {
    fn for_library_track(track: &Track, _library: &LibraryDatabase) -> Self {
        Self {
            title: track.title.clone(),
            artist: track.artist.clone().or_else(|| track.album_artist.clone()),
            album: track.album.clone(),
            #[cfg(target_os = "linux")]
            duration_seconds: track.duration_seconds.map(u64::from),
            #[cfg(any(target_os = "linux", target_os = "windows"))]
            art_path: track.cover_art_path.clone(),
            #[cfg(target_os = "windows")]
            custom_art_path: _library
                .connection
                .query_row(
                    "SELECT cover_path FROM album_covers WHERE album_id = ?1",
                    [album_key_for_track(track)],
                    |row| row.get(0),
                )
                .optional()
                .ok()
                .flatten(),
        }
    }
}

fn parse_cached_genres(value: String) -> Vec<String> {
    let genres = serde_json::from_str::<Vec<String>>(&value)
        .unwrap_or_default()
        .into_iter()
        .filter_map(|genre| clean_text(Some(genre)))
        .collect::<Vec<_>>();

    normalize_genres(genres)
}

fn parse_assigned_genres(value: String) -> Vec<String> {
    let genres = serde_json::from_str::<Vec<String>>(&value).unwrap_or_default();

    normalize_manual_genres(genres)
}

fn normalize_manual_genres(genres: Vec<String>) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut normalized = Vec::new();

    for genre in genres {
        for candidate in genre.split([',', ';', '\0']) {
            let Some(genre) = clean_text(Some(candidate.to_owned())) else {
                continue;
            };
            let key = genre.to_lowercase();

            if seen.insert(key) {
                normalized.push(genre);
            }
        }
    }

    normalized
}

fn normalize_video_type(value: &str) -> String {
    match value {
        "music_video"
        | "live_show"
        | "concert"
        | "interview_documentary"
        | "behind_the_scenes"
        | "other" => value.to_owned(),
        _ => "other".to_owned(),
    }
}

fn normalize_video_source(value: &str) -> String {
    match value {
        "local_file" | "dvd_import" => value.to_owned(),
        _ => "local_file".to_owned(),
    }
}

fn favorite_track_ids(connection: &Connection) -> rusqlite::Result<HashSet<String>> {
    let mut statement = connection.prepare("SELECT track_id FROM track_favorites")?;
    let ids = statement
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<HashSet<_>>>()?;

    Ok(ids)
}

fn playback_history_by_id(
    connection: &Connection,
) -> rusqlite::Result<HashMap<String, PlaybackHistory>> {
    let mut statement = connection
        .prepare("SELECT id, play_count, last_played_at FROM tracks WHERE play_count > 0")?;
    let rows = statement.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            PlaybackHistory {
                play_count: row.get(1)?,
                last_played_at: row.get(2)?,
            },
        ))
    })?;

    rows.collect()
}

fn existing_videos_by_id(connection: &Connection) -> rusqlite::Result<HashMap<String, VideoEntry>> {
    let mut statement = connection.prepare(
        "
        SELECT
            id,
            file_path,
            file_name,
            title,
            artist,
            video_type,
            source,
            release_or_collection,
            year,
            venue,
            city,
            country,
            description_or_notes,
            duration_seconds,
            thumbnail_path,
            last_position_seconds,
            play_count,
            last_played_at,
            created_at,
            updated_at
        FROM videos
        ",
    )?;
    let rows = statement.query_map([], row_to_video)?;
    let mut videos = HashMap::new();

    for row in rows {
        let video = row?;
        videos.insert(video.id.clone(), video);
    }

    Ok(videos)
}

fn upsert_meta(connection: &Connection, key: &str, value: &str) -> rusqlite::Result<()> {
    connection.execute(
        "
        INSERT INTO library_meta (key, value)
        VALUES (?1, ?2)
        ON CONFLICT(key) DO UPDATE SET value = excluded.value
        ",
        params![key, value],
    )?;

    Ok(())
}

fn scan_directory(
    directory: &Path,
    scanned_at: i64,
    cover_art_dir: Option<&Path>,
    album_art_paths: &mut HashMap<String, CachedCoverArt>,
    tracks: &mut Vec<Track>,
    progress: &mut impl FnMut(&Path, bool),
) -> Result<(), String> {
    let scan_error = |error| format!("Could not scan {}: {error}", directory.display());
    let mut entries = fs::read_dir(directory)
        .map_err(scan_error)?
        .collect::<io::Result<Vec<_>>>()
        .map_err(scan_error)?;
    entries.sort_by_key(|entry| entry.path());

    for entry in entries {
        let path = entry.path();
        let file_type = entry
            .file_type()
            .map_err(|error| format!("Could not scan {}: {error}", path.display()))?;

        if file_type.is_dir() {
            scan_directory(
                &path,
                scanned_at,
                cover_art_dir,
                album_art_paths,
                tracks,
                progress,
            )?;
        } else if file_type.is_file() && is_supported_audio_file(&path) {
            if let Some((original, kind)) = tag_sidecar(&path) {
                if let (Some(original), "backup") = (original, kind) {
                    let original_path = path.with_file_name(original);
                    if !original_path.try_exists().map_err(scan_error)? {
                        return Err(format!(
                            "An earlier tag edit left the original track at {}. Restore it as {} and then rescan.",
                            path.display(), original_path.display(),
                        ));
                    }
                }
                continue;
            }
            if fs::File::open(&path).is_err() {
                progress(&path, true);
                continue;
            }
            if let Some((mut track, embedded_cover_art)) = track_from_path(path.clone(), scanned_at)
            {
                let album_art_key = album_art_key_for_track(&track, &path);
                let existing_priority = album_art_paths
                    .get(&album_art_key)
                    .map(|cover_art| cover_art.priority);
                let should_check_cover_art =
                    !matches!(existing_priority, Some(CoverArtPriority::Embedded))
                        && (existing_priority.is_none() || embedded_cover_art.is_some());

                if should_check_cover_art {
                    if let Some(candidate) = cover_art_candidate(
                        cover_art_dir,
                        &album_art_key,
                        &path,
                        embedded_cover_art.as_ref(),
                    ) {
                        let should_update = album_art_paths
                            .get(&album_art_key)
                            .map(|current| candidate.priority > current.priority)
                            .unwrap_or(true);

                        if should_update {
                            for existing_track in tracks.iter_mut() {
                                let existing_path = PathBuf::from(&existing_track.file_path);
                                if album_art_key_for_track(existing_track, &existing_path)
                                    == album_art_key
                                {
                                    existing_track.cover_art_path = Some(candidate.path.clone());
                                }
                            }

                            album_art_paths.insert(album_art_key.clone(), candidate);
                        }
                    }
                }

                if let Some(cover_art) = album_art_paths.get(&album_art_key) {
                    track.cover_art_path = Some(cover_art.path.clone());
                }

                tracks.push(track);
                progress(&path, false);
            } else {
                progress(&path, true);
            }
        }
    }

    Ok(())
}

#[cfg(test)]
fn scan_audio_directory_root(
    root_path: &Path,
    scanned_at: i64,
    cover_art_dir: Option<&Path>,
) -> Result<Vec<Track>, String> {
    scan_audio_directory_roots([root_path], scanned_at, cover_art_dir)
}

#[cfg(test)]
fn scan_audio_directory_roots<'a>(
    roots: impl IntoIterator<Item = &'a Path>,
    scanned_at: i64,
    cover_art_dir: Option<&Path>,
) -> Result<Vec<Track>, String> {
    let mut tracks = Vec::new();
    let mut album_art_paths = HashMap::<String, CachedCoverArt>::new();
    for root in roots {
        scan_directory(
            root,
            scanned_at,
            cover_art_dir,
            &mut album_art_paths,
            &mut tracks,
            &mut |_, _| {},
        )?;
    }
    tracks.sort_by(|left, right| left.file_path.cmp(&right.file_path));
    tracks.dedup_by(|left, right| left.file_path == right.file_path);

    Ok(tracks)
}

fn scan_video_directory_root(
    root_path: &Path,
    scanned_at: i64,
    thumbnail_dir: Option<&Path>,
) -> Result<Vec<VideoEntry>, String> {
    let mut videos = Vec::new();
    scan_video_directory(root_path, scanned_at, thumbnail_dir, &mut videos)?;
    videos.sort_by(|left, right| left.file_path.cmp(&right.file_path));

    Ok(videos)
}

fn scan_video_directory(
    directory: &Path,
    scanned_at: i64,
    thumbnail_dir: Option<&Path>,
    videos: &mut Vec<VideoEntry>,
) -> Result<(), String> {
    let entries = match fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(_) => return Ok(()),
    };
    let mut entries = entries.filter_map(Result::ok).collect::<Vec<_>>();
    entries.sort_by_key(|entry| entry.path());

    for entry in entries {
        let file_type = match entry.file_type() {
            Ok(file_type) => file_type,
            Err(_) => continue,
        };
        let path = entry.path();

        if file_type.is_dir() {
            scan_video_directory(&path, scanned_at, thumbnail_dir, videos)?;
        } else if file_type.is_file() && is_supported_video_file(&path) {
            if let Some(video) = video_from_path(path, scanned_at, thumbnail_dir) {
                videos.push(video);
            }
        }
    }

    Ok(())
}

fn is_supported_audio_file(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .map(|extension| {
            SUPPORTED_EXTENSIONS
                .iter()
                .any(|supported| extension.eq_ignore_ascii_case(supported))
        })
        .unwrap_or(false)
}

fn is_supported_video_file(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .map(|extension| {
            SUPPORTED_VIDEO_EXTENSIONS
                .iter()
                .any(|supported| extension.eq_ignore_ascii_case(supported))
        })
        .unwrap_or(false)
}

fn video_from_path(
    path: PathBuf,
    scanned_at: i64,
    thumbnail_dir: Option<&Path>,
) -> Option<VideoEntry> {
    let path_string = path.to_string_lossy().into_owned();
    let file_name = path.file_name()?.to_string_lossy().into_owned();
    let duration_seconds = ffprobe_video_duration_seconds(&path);
    let thumbnail_path = thumbnail_dir
        .and_then(|thumbnail_dir| generate_video_thumbnail(&path, duration_seconds, thumbnail_dir));

    Some(VideoEntry {
        id: path_string.clone(),
        file_path: path_string,
        file_name,
        title: video_title_from_path(&path),
        artist: None,
        video_type: "other".to_owned(),
        source: "local_file".to_owned(),
        release_or_collection: None,
        year: None,
        venue: None,
        city: None,
        country: None,
        description_or_notes: None,
        duration_seconds,
        thumbnail_path,
        last_position_seconds: 0,
        play_count: 0,
        last_played_at: None,
        created_at: scanned_at,
        updated_at: scanned_at,
    })
}

#[cfg(target_os = "linux")]
fn ffprobe_video_duration_seconds(path: &Path) -> Option<u32> {
    let output = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-show_entries",
            "format=duration",
            "-of",
            "default=nokey=1:noprint_wrappers=1",
        ])
        .arg(path)
        .output()
        .ok()?;

    if !output.status.success() {
        return None;
    }

    let value = String::from_utf8_lossy(&output.stdout);
    let seconds = value.trim().parse::<f64>().ok()?;

    if seconds.is_finite() && seconds > 0.0 {
        Some(seconds.round() as u32)
    } else {
        None
    }
}

#[cfg(not(target_os = "linux"))]
fn ffprobe_video_duration_seconds(_path: &Path) -> Option<u32> {
    None
}

#[cfg(target_os = "linux")]
fn generate_video_thumbnail(
    path: &Path,
    duration_seconds: Option<u32>,
    thumbnail_dir: &Path,
) -> Option<String> {
    fs::create_dir_all(thumbnail_dir).ok()?;
    let file_info = file_info(path);
    let source_key = format!(
        "{}\0{}\0{}",
        path.to_string_lossy(),
        file_info.file_size.unwrap_or(0),
        file_info.modified_time.unwrap_or(0),
    );
    let thumbnail_path = thumbnail_dir.join(format!("{:016x}.jpg", stable_hash(&source_key)));

    if thumbnail_path.exists() {
        return Some(thumbnail_path.to_string_lossy().into_owned());
    }

    let seek_seconds = match duration_seconds {
        Some(duration) if duration >= 300 => 30,
        Some(duration) if duration > 10 => (duration / 10).max(1),
        _ => 1,
    };
    let output = Command::new("ffmpeg")
        .args(["-y", "-hide_banner", "-loglevel", "error", "-ss"])
        .arg(seek_seconds.to_string())
        .arg("-i")
        .arg(path)
        .args(["-frames:v", "1", "-vf", "scale=640:-1"])
        .arg(&thumbnail_path)
        .output()
        .ok()?;

    if output.status.success() && thumbnail_path.exists() {
        Some(thumbnail_path.to_string_lossy().into_owned())
    } else {
        let _ = fs::remove_file(&thumbnail_path);
        None
    }
}

#[cfg(not(target_os = "linux"))]
fn generate_video_thumbnail(
    _path: &Path,
    _duration_seconds: Option<u32>,
    _thumbnail_dir: &Path,
) -> Option<String> {
    None
}

fn track_from_path(path: PathBuf, scanned_at: i64) -> Option<(Track, Option<EmbeddedCoverArt>)> {
    let metadata = read_track_metadata(&path);
    let file_info = file_info(&path);
    let path_string = path.to_string_lossy().into_owned();
    let file_name = path.file_name()?.to_string_lossy().into_owned();
    let extension = path.extension()?.to_string_lossy().to_ascii_lowercase();
    let title = metadata
        .title
        .clone()
        .unwrap_or_else(|| title_from_path(&path));

    let track = Track {
        id: path_string.clone(),
        file_path: path_string,
        file_name,
        extension,
        title,
        artist: metadata.artist,
        album: metadata.album,
        album_artist: metadata.album_artist,
        genres: normalize_genres(metadata.genres),
        track_number: metadata.track_number,
        disc_number: metadata.disc_number,
        year: metadata.year,
        duration_seconds: metadata.duration_seconds,
        modified_time: file_info.modified_time,
        file_size: file_info.file_size,
        scanned_at: Some(scanned_at),
        cover_art_path: None,
        lyrics_path: None,
        lyrics_kind: None,
        is_favorite: false,
        play_count: 0,
        last_played_at: None,
    };
    let lyrics = lyrics_file_for_track(&path, &track.title);
    let track = Track {
        lyrics_path: lyrics
            .as_ref()
            .map(|lyrics| lyrics.path.to_string_lossy().into_owned()),
        lyrics_kind: lyrics.as_ref().map(|lyrics| lyrics.kind.to_owned()),
        ..track
    };

    Some((track, metadata.embedded_cover_art))
}

#[derive(Debug, Default)]
struct FileInfo {
    modified_time: Option<i64>,
    file_size: Option<i64>,
}

fn file_info(path: &Path) -> FileInfo {
    let Ok(metadata) = fs::metadata(path) else {
        return FileInfo::default();
    };

    FileInfo {
        modified_time: metadata.modified().ok().and_then(system_time_to_unix),
        file_size: i64::try_from(metadata.len()).ok(),
    }
}

fn album_key_for_track(track: &Track) -> String {
    let title = track.album.as_deref().unwrap_or("Unknown Album");
    let artist = track
        .album_artist
        .as_deref()
        .or(track.artist.as_deref())
        .unwrap_or("Unknown Artist");

    format!("{}\0{}", artist.to_lowercase(), title.to_lowercase())
}

fn artist_key_for_track(track: &Track) -> String {
    let artist = track
        .artist
        .as_deref()
        .or(track.album_artist.as_deref())
        .unwrap_or("Unknown Artist");

    artist_key_for_name(artist)
}

fn artist_key_for_name(artist: &str) -> String {
    artist.trim().to_lowercase()
}

fn normalize_playlist_name(name: &str) -> String {
    name.trim().to_lowercase()
}

fn apply_genre_assignments(tracks: &mut [Track], assignments: &GenreAssignmentMaps) {
    for track in tracks {
        if let Some(genres) = assignments.albums.get(&album_key_for_track(track)) {
            track.genres = genres.clone();
        } else if let Some(genres) = assignments.artists.get(&artist_key_for_track(track)) {
            track.genres = genres.clone();
        }
    }
}

fn cached_album_tracks(library: &LibraryDatabase, album_id: &str) -> Result<Vec<Track>, String> {
    if album_id.trim().is_empty() {
        return Err("Album is not in the library cache.".to_owned());
    }

    let tracks = library
        .load_cache()?
        .tracks
        .into_iter()
        .filter(|track| album_key_for_track(track) == album_id)
        .collect::<Vec<_>>();

    if tracks.is_empty() {
        Err("Album is not in the library cache.".to_owned())
    } else {
        Ok(tracks)
    }
}

fn shared_tag_value<T: Clone + PartialEq>(
    values: impl IntoIterator<Item = Option<T>>,
) -> SharedTagValue<T> {
    let mut values = values.into_iter();
    let Some(first) = values.next() else {
        return SharedTagValue {
            mixed: false,
            value: None,
        };
    };
    let mixed = values.any(|value| value != first);

    SharedTagValue {
        mixed,
        value: if mixed { None } else { first },
    }
}

fn shared_album_tag_values(values: &[TrackTagValues]) -> AlbumSharedTagValues {
    AlbumSharedTagValues {
        album: shared_tag_value(values.iter().map(|value| value.album.clone())),
        album_artist: shared_tag_value(values.iter().map(|value| value.album_artist.clone())),
        artist: shared_tag_value(values.iter().map(|value| value.artist.clone())),
        genre: shared_tag_value(values.iter().map(|value| value.genre.clone())),
        year: shared_tag_value(values.iter().map(|value| value.year)),
    }
}

fn validate_text_field_update(field: &TagFieldUpdate<String>, label: &str) -> Result<(), String> {
    if let TagFieldUpdate::Set(value) = field {
        if normalized_request_text(Some(value)).is_none() {
            return Err(format!(
                "{label} cannot be blank when set. Choose Clear to remove it."
            ));
        }
    }

    Ok(())
}

fn validate_update_album_tags_request(request: &UpdateAlbumTagsRequest) -> Result<(), String> {
    if request.album_id.trim().is_empty() {
        return Err("Album is not in the library cache.".to_owned());
    }

    validate_text_field_update(&request.album, "Album title")?;
    validate_text_field_update(&request.album_artist, "Album artist")?;
    validate_text_field_update(&request.artist, "Artist")?;
    validate_text_field_update(&request.genre, "Genre")?;
    if matches!(request.year, TagFieldUpdate::Set(0)) {
        return Err("Year must be a positive integer.".to_owned());
    }

    if album_tag_field_mask(request) == TagFieldMask::default() {
        return Err("Choose at least one album field to change.".to_owned());
    }

    Ok(())
}

fn apply_text_field_update(
    current: Option<String>,
    update: &TagFieldUpdate<String>,
) -> Option<String> {
    match update {
        TagFieldUpdate::Unchanged => current,
        TagFieldUpdate::Set(value) => normalized_request_text(Some(value)),
        TagFieldUpdate::Clear => None,
    }
}

fn apply_year_field_update(current: Option<u16>, update: &TagFieldUpdate<u16>) -> Option<u16> {
    match update {
        TagFieldUpdate::Unchanged => current,
        TagFieldUpdate::Set(value) => Some(*value),
        TagFieldUpdate::Clear => None,
    }
}

fn album_tag_request_for_track(
    track_id: &str,
    values: TrackTagValues,
    changes: &UpdateAlbumTagsRequest,
) -> UpdateTrackTagsRequest {
    UpdateTrackTagsRequest {
        track_id: track_id.to_owned(),
        title: values.title,
        artist: apply_text_field_update(values.artist, &changes.artist),
        album: apply_text_field_update(values.album, &changes.album),
        album_artist: apply_text_field_update(values.album_artist, &changes.album_artist),
        genre: apply_text_field_update(values.genre, &changes.genre),
        year: apply_year_field_update(values.year, &changes.year),
        track_number: values.track_number,
        disc_number: values.disc_number,
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct TagFieldMask {
    title: bool,
    artist: bool,
    album: bool,
    album_artist: bool,
    genre: bool,
    year: bool,
    track_number: bool,
    disc_number: bool,
}

impl TagFieldMask {
    #[cfg(test)]
    fn all() -> Self {
        Self {
            title: true,
            artist: true,
            album: true,
            album_artist: true,
            genre: true,
            year: true,
            track_number: true,
            disc_number: true,
        }
    }

    fn any(self) -> bool {
        self.title
            || self.artist
            || self.album
            || self.album_artist
            || self.genre
            || self.year
            || self.track_number
            || self.disc_number
    }
}

fn tag_field_mask_from_names(fields: &[String]) -> Result<TagFieldMask, String> {
    let mut mask = TagFieldMask::default();
    for field in fields {
        match field.as_str() {
            "title" => mask.title = true,
            "artist" => mask.artist = true,
            "album" => mask.album = true,
            "albumArtist" => mask.album_artist = true,
            "genre" => mask.genre = true,
            "year" => mask.year = true,
            "trackNumber" => mask.track_number = true,
            "discNumber" => mask.disc_number = true,
            _ => return Err(format!("Unknown tag field: {field}")),
        }
    }
    if !mask.any() {
        return Err("Choose at least one tag field to change.".to_owned());
    }
    Ok(mask)
}

fn album_tag_field_mask(request: &UpdateAlbumTagsRequest) -> TagFieldMask {
    TagFieldMask {
        artist: !matches!(request.artist, TagFieldUpdate::Unchanged),
        album: !matches!(request.album, TagFieldUpdate::Unchanged),
        album_artist: !matches!(request.album_artist, TagFieldUpdate::Unchanged),
        genre: !matches!(request.genre, TagFieldUpdate::Unchanged),
        year: !matches!(request.year, TagFieldUpdate::Unchanged),
        ..TagFieldMask::default()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FileContentFingerprint {
    size: u64,
    hash: u64,
}

fn file_content_fingerprint(path: &Path) -> Result<FileContentFingerprint, String> {
    let mut file = fs::File::open(path)
        .map_err(|error| format!("Could not open selected track for verification: {error}"))?;
    let mut buffer = [0_u8; 64 * 1024];
    let mut hasher = DefaultHasher::new();
    let mut size = 0_u64;

    loop {
        let read = file
            .read(&mut buffer)
            .map_err(|error| format!("Could not verify selected track bytes: {error}"))?;
        if read == 0 {
            break;
        }
        size = size.saturating_add(read as u64);
        hasher.write(&buffer[..read]);
    }

    Ok(FileContentFingerprint {
        size,
        hash: hasher.finish(),
    })
}

fn hash_file_region<H: Hasher>(
    file: &mut fs::File,
    start: u64,
    length: u64,
    hasher: &mut H,
) -> Result<(), String> {
    file.seek(SeekFrom::Start(start))
        .map_err(|error| format!("Could not seek while verifying audio: {error}"))?;
    let mut remaining = length;
    let mut buffer = [0_u8; 64 * 1024];
    while remaining > 0 {
        let take = remaining.min(buffer.len() as u64) as usize;
        file.read_exact(&mut buffer[..take])
            .map_err(|error| format!("Could not read audio for verification: {error}"))?;
        hasher.write(&buffer[..take]);
        remaining -= take as u64;
    }
    Ok(())
}

fn audio_payload_fingerprint_with_hasher<H: Hasher>(
    path: &Path,
    hasher: &mut H,
    portable: bool,
) -> Result<u64, String> {
    let tagged_file = read_tagged_file(path)?;
    let file_type = tagged_file.file_type();
    if portable {
        let domain: &[u8] = match file_type {
            FileType::Flac => b"flac\0",
            FileType::Mpeg => b"mp3\0",
            FileType::Wav => b"wav\0",
            FileType::Mp4 => b"mp4\0",
            FileType::Vorbis => b"vorbis\0",
            FileType::Opus => b"opus\0",
            _ => return Err("This audio format has no portable identity path.".to_owned()),
        };
        hasher.write(domain);
        hasher.write_u32(tagged_file.properties().sample_rate().unwrap_or(0));
        hasher.write_u8(tagged_file.properties().channels().unwrap_or(0));
    }
    let mut file = fs::File::open(path)
        .map_err(|error| format!("Could not inspect audio payload: {error}"))?;
    let length = file
        .metadata()
        .map_err(|error| format!("Could not inspect audio size: {error}"))?
        .len();
    let mut audio_size = 0_u64;

    match file_type {
        FileType::Flac => {
            let mut signature = [0_u8; 4];
            file.read_exact(&mut signature)
                .map_err(|error| format!("Could not read FLAC signature: {error}"))?;
            if &signature != b"fLaC" {
                return Err("Invalid FLAC signature during audio verification.".to_owned());
            }
            let mut offset = 4_u64;
            loop {
                let mut header = [0_u8; 4];
                file.read_exact(&mut header)
                    .map_err(|error| format!("Could not read FLAC metadata: {error}"))?;
                let block_type = header[0] & 0x7f;
                let block_size = u32::from_be_bytes([0, header[1], header[2], header[3]]) as u64;
                let block_start = offset
                    .checked_add(4)
                    .ok_or_else(|| "FLAC metadata offset overflowed.".to_owned())?;
                offset = block_start
                    .checked_add(block_size)
                    .ok_or_else(|| "FLAC metadata offset overflowed.".to_owned())?;
                if offset > length {
                    return Err("FLAC metadata exceeds the file size.".to_owned());
                }
                if (portable && block_type == 0)
                    || (!portable && block_type != 1 && block_type != 4)
                {
                    hasher.write_u8(block_type);
                    hasher.write_u64(block_size);
                    hash_file_region(&mut file, block_start, block_size, hasher)?;
                }
                if header[0] & 0x80 != 0 {
                    break;
                }
                file.seek(SeekFrom::Start(offset))
                    .map_err(|error| format!("Could not skip FLAC metadata: {error}"))?;
            }
            audio_size = length - offset;
            hash_file_region(&mut file, offset, audio_size, hasher)?;
        }
        FileType::Mpeg => {
            let mut offset = 0_u64;
            if length >= 10 {
                let mut header = [0_u8; 10];
                file.read_exact(&mut header)
                    .map_err(|error| format!("Could not read MP3 header: {error}"))?;
                if &header[..3] == b"ID3" {
                    if header[6..10].iter().any(|byte| byte & 0x80 != 0) {
                        return Err("Invalid MP3 ID3 size during audio verification.".to_owned());
                    }
                    let size = header[6..10]
                        .iter()
                        .fold(0_u64, |value, byte| (value << 7) | u64::from(*byte));
                    offset = 10 + size + if header[5] & 0x10 != 0 { 10 } else { 0 };
                }
            }
            if offset > length {
                return Err("MP3 ID3 tag exceeds the file size.".to_owned());
            }
            let mut audio_end = length;
            if portable && length >= 128 {
                file.seek(SeekFrom::Start(length - 128))
                    .map_err(|error| error.to_string())?;
                let mut signature = [0_u8; 3];
                file.read_exact(&mut signature)
                    .map_err(|error| error.to_string())?;
                if &signature == b"TAG" {
                    audio_end -= 128;
                }
            }
            if portable && audio_end >= 32 {
                file.seek(SeekFrom::Start(audio_end - 32))
                    .map_err(|error| error.to_string())?;
                let mut footer = [0_u8; 32];
                file.read_exact(&mut footer)
                    .map_err(|error| error.to_string())?;
                if &footer[..8] == b"APETAGEX" {
                    let tag_size = u32::from_le_bytes(footer[12..16].try_into().unwrap()) as u64;
                    if tag_size > audio_end - offset {
                        return Err("Invalid trailing MP3 APE tag.".to_owned());
                    }
                    audio_end -= tag_size;
                }
            }
            audio_size = audio_end
                .checked_sub(offset)
                .ok_or_else(|| "Invalid MP3 payload size.".to_owned())?;
            hash_file_region(&mut file, offset, audio_size, hasher)?;
        }
        FileType::Wav => {
            let mut header = [0_u8; 12];
            file.read_exact(&mut header)
                .map_err(|error| format!("Could not read WAV header: {error}"))?;
            if &header[..4] != b"RIFF" || &header[8..12] != b"WAVE" {
                return Err("Invalid RIFF/WAVE header during audio verification.".to_owned());
            }
            let mut offset = 12_u64;
            while offset + 8 <= length {
                file.seek(SeekFrom::Start(offset))
                    .map_err(|error| format!("Could not seek to WAV chunk: {error}"))?;
                let mut chunk = [0_u8; 8];
                file.read_exact(&mut chunk)
                    .map_err(|error| format!("Could not read WAV chunk: {error}"))?;
                let size = u32::from_le_bytes(chunk[4..8].try_into().unwrap()) as u64;
                let padded = size + (size & 1);
                let next = offset
                    .checked_add(8 + padded)
                    .ok_or_else(|| "WAV chunk offset overflowed.".to_owned())?;
                if next > length {
                    return Err("WAV chunk exceeds the file size.".to_owned());
                }
                if (portable && (&chunk[..4] == b"data" || &chunk[..4] == b"fmt "))
                    || (!portable && &chunk[..4] != b"ID3 " && &chunk[..4] != b"id3 ")
                {
                    hasher.write(&chunk);
                    hash_file_region(&mut file, offset + 8, padded, hasher)?;
                    audio_size += 8 + padded;
                }
                offset = next;
            }
            if offset != length {
                return Err("Unparsed WAV trailer would make preservation uncertain.".to_owned());
            }
        }
        FileType::Mp4 => {
            let mut offset = 0_u64;
            while offset + 8 <= length {
                file.seek(SeekFrom::Start(offset))
                    .map_err(|error| format!("Could not seek to MP4 box: {error}"))?;
                let mut header = [0_u8; 8];
                file.read_exact(&mut header)
                    .map_err(|error| format!("Could not read MP4 box: {error}"))?;
                let short_size = u32::from_be_bytes(header[..4].try_into().unwrap()) as u64;
                let (box_size, header_size) = if short_size == 1 {
                    let mut extended = [0_u8; 8];
                    file.read_exact(&mut extended)
                        .map_err(|error| format!("Could not read extended MP4 box: {error}"))?;
                    (u64::from_be_bytes(extended), 16_u64)
                } else if short_size == 0 {
                    (length - offset, 8_u64)
                } else {
                    (short_size, 8_u64)
                };
                let next = offset
                    .checked_add(box_size)
                    .ok_or_else(|| "MP4 box offset overflowed.".to_owned())?;
                if box_size < header_size || next > length {
                    return Err("MP4 box exceeds the file size.".to_owned());
                }
                if &header[4..8] == b"mdat" {
                    let payload_size = box_size - header_size;
                    hasher.write_u64(payload_size);
                    hash_file_region(&mut file, offset + header_size, payload_size, hasher)?;
                    audio_size += payload_size;
                }
                offset = next;
            }
            if offset != length || audio_size == 0 {
                return Err("MP4 audio payload could not be verified.".to_owned());
            }
        }
        FileType::Vorbis | FileType::Opus => {
            let skipped_packets = if file_type == FileType::Opus { 2 } else { 3 };
            let mut packet_index = 0_usize;
            while file.stream_position().map_err(|error| error.to_string())? < length {
                let mut header = [0_u8; 27];
                file.read_exact(&mut header)
                    .map_err(|error| format!("Could not read Ogg page: {error}"))?;
                if &header[..4] != b"OggS" || header[4] != 0 {
                    return Err("Invalid Ogg page during audio verification.".to_owned());
                }
                let mut segments = vec![0_u8; header[26] as usize];
                file.read_exact(&mut segments)
                    .map_err(|error| format!("Could not read Ogg segments: {error}"))?;
                for segment_size in segments {
                    let mut segment = vec![0_u8; segment_size as usize];
                    file.read_exact(&mut segment)
                        .map_err(|error| format!("Could not read Ogg packet: {error}"))?;
                    if packet_index >= skipped_packets || (portable && packet_index != 1) {
                        hasher.write(&segment);
                        audio_size += segment.len() as u64;
                    }
                    if segment_size < 255 {
                        if packet_index >= skipped_packets || (portable && packet_index != 1) {
                            hasher.write_u8(0xff);
                        }
                        packet_index += 1;
                    }
                }
            }
            if packet_index <= skipped_packets {
                return Err("Ogg audio packets could not be verified.".to_owned());
            }
        }
        _ => return Err("This audio format has no verified payload preservation path.".to_owned()),
    }

    Ok(audio_size)
}

fn audio_payload_fingerprint(path: &Path) -> Result<FileContentFingerprint, String> {
    let mut hasher = DefaultHasher::new();
    let size = audio_payload_fingerprint_with_hasher(path, &mut hasher, false)?;
    Ok(FileContentFingerprint {
        size,
        hash: hasher.finish(),
    })
}

fn unselected_tag_item(key: ItemKey, mask: TagFieldMask) -> bool {
    !(mask.title && key == ItemKey::TrackTitle
        || mask.artist && key == ItemKey::TrackArtist
        || mask.album && key == ItemKey::AlbumTitle
        || mask.album_artist && (key == ItemKey::AlbumArtist || key == ItemKey::AlbumArtists)
        || mask.genre && key == ItemKey::Genre
        || mask.year && (key == ItemKey::Year || key == ItemKey::RecordingDate)
        || mask.track_number && key == ItemKey::TrackNumber
        || mask.disc_number && key == ItemKey::DiscNumber)
}

fn unrelated_tag_snapshot(
    path: &Path,
    mask: TagFieldMask,
) -> Result<(TagWritePlan, Vec<String>), String> {
    let tagged_file = read_tagged_file(path)?;
    let plan = tag_editing_assessment(path, &tagged_file)
        .plan
        .ok_or_else(|| "Tag container changed during verification.".to_owned())?;
    let mut items = Vec::new();
    for tag in tagged_file.tags() {
        for item in tag.items() {
            if unselected_tag_item(item.key(), mask) {
                let mut hasher = DefaultHasher::new();
                item.value().hash(&mut hasher);
                items.push(format!(
                    "{:?}:{:?}:{}",
                    tag.tag_type(),
                    item.key(),
                    hasher.finish()
                ));
            }
        }
        for picture in tag.pictures() {
            let mut hasher = DefaultHasher::new();
            picture.data().hash(&mut hasher);
            items.push(format!(
                "{:?}:picture:{:?}:{:?}:{:?}:{}",
                tag.tag_type(),
                picture.pic_type(),
                picture.mime_type(),
                picture.description(),
                hasher.finish(),
            ));
        }
    }
    items.sort();
    Ok((plan, items))
}

fn validate_album_target_preflight(track: &Track, path: &Path) -> Result<(), String> {
    let metadata =
        fs::metadata(path).map_err(|error| format!("Could not read selected track: {error}"))?;
    if metadata.permissions().readonly() {
        return Err("Selected track is read-only.".to_owned());
    }
    if track
        .file_size
        .is_some_and(|size| size != metadata.len() as i64)
    {
        return Err("Selected track changed outside Cassette since the library scan.".to_owned());
    }
    let modified_time = metadata.modified().ok().and_then(system_time_to_unix);
    if track.modified_time.is_some() && track.modified_time != modified_time {
        return Err("Selected track changed outside Cassette since the library scan.".to_owned());
    }

    Ok(())
}

struct PreparedAlbumTagEdit {
    track: Track,
    path: PathBuf,
    request: UpdateTrackTagsRequest,
    mask: TagFieldMask,
    original_fingerprint: FileContentFingerprint,
    temp_path: PathBuf,
    backup_path: PathBuf,
}

fn prepare_album_tag_edit(
    track: Track,
    path: PathBuf,
    changes: &UpdateAlbumTagsRequest,
    mask: TagFieldMask,
) -> Result<PreparedAlbumTagEdit, String> {
    validate_album_target_preflight(&track, &path)?;
    let original_fingerprint = file_content_fingerprint(&path)?;
    let original_audio = audio_payload_fingerprint(&path)?;
    let original_unrelated = unrelated_tag_snapshot(&path, mask)?;
    let tagged_file = read_tagged_file(&path)?;
    let assessment = tag_editing_assessment(&path, &tagged_file);
    if assessment.plan.is_none() {
        return Err(assessment
            .unsupported_reason
            .unwrap_or_else(|| "This tag container is not safely writable.".to_owned()));
    }
    let request =
        album_tag_request_for_track(&track.id, track_tag_values_from_file(&tagged_file), changes);
    validate_update_track_tags_request(&request)?;

    let original_metadata =
        fs::metadata(&path).map_err(|error| format!("Could not read selected track: {error}"))?;
    let temp_path = unique_sidecar_path(&path, "tmp")?;
    let backup_path = unique_sidecar_path(&path, "backup")?;
    if let Err(error) = fs::copy(&path, &temp_path) {
        cleanup_file(&temp_path);
        return Err(format!("Could not create safe editing copy: {error}"));
    }
    if let Err(error) = fs::set_permissions(&temp_path, original_metadata.permissions()) {
        cleanup_file(&temp_path);
        return Err(format!("Could not preserve file permissions: {error}"));
    }
    if let Err(error) = write_tags_to_temp_file(&temp_path, &request, mask)
        .and_then(|()| {
            sync_file(&temp_path).map_err(|error| format!("Could not flush edited tags: {error}"))
        })
        .and_then(|()| verify_tag_values(&temp_path, &request, mask))
        .and_then(|()| {
            if audio_payload_fingerprint(&temp_path)? == original_audio
                && unrelated_tag_snapshot(&temp_path, mask)? == original_unrelated
            {
                Ok(())
            } else {
                Err(format!(
                    "{}: audio or unrelated metadata changed in the editing copy; the original was preserved.",
                    track.file_name
                ))
            }
        })
    {
        cleanup_file(&temp_path);
        return Err(error);
    }

    Ok(PreparedAlbumTagEdit {
        track,
        path,
        request,
        mask,
        original_fingerprint,
        temp_path,
        backup_path,
    })
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum AlbumBatchStage {
    BeforeBatchReplace(Vec<PathBuf>),
    BeforeReplace(usize),
    AfterReplace(usize),
    BeforeRollback(usize),
}

fn emit_album_tag_progress(
    app: &AppHandle,
    phase: &str,
    completed: usize,
    total: usize,
    file_name: Option<String>,
) {
    let _ = app.emit(
        "album-tag-update-progress",
        AlbumTagUpdateProgress {
            phase: phase.to_owned(),
            completed,
            total,
            file_name,
        },
    );
}

fn cleanup_prepared_album_tag_edits(prepared: &[PreparedAlbumTagEdit]) {
    for item in prepared {
        cleanup_file(&item.temp_path);
    }
}

#[derive(Debug)]
struct AlbumRollbackFailure {
    message: String,
    backup_path: Option<String>,
    recovery_path: Option<String>,
}

fn existing_recovery_path(path: &Path) -> Option<String> {
    path.try_exists()
        .ok()
        .filter(|exists| *exists)
        .map(|_| path.to_string_lossy().into_owned())
}

fn album_rollback_failure(
    message: String,
    backup_path: &Path,
    recovery_path: &Path,
) -> AlbumRollbackFailure {
    AlbumRollbackFailure {
        message,
        backup_path: existing_recovery_path(backup_path),
        recovery_path: existing_recovery_path(recovery_path),
    }
}

fn rollback_prepared_album_tag_edit<F>(
    index: usize,
    item: &PreparedAlbumTagEdit,
    hook: &mut F,
) -> Result<(), AlbumRollbackFailure>
where
    F: FnMut(AlbumBatchStage) -> Result<(), String>,
{
    let failure = |message: String| album_rollback_failure(message, &item.backup_path, &item.path);
    hook(AlbumBatchStage::BeforeRollback(index)).map_err(failure)?;
    let recovery = unique_sidecar_path(&item.path, "failed").map_err(failure)?;
    retain_tag_backup(&item.path, &recovery).map_err(|error| {
        failure(format!(
            "Could not retain the edited copy of {}: {error}",
            item.track.file_name
        ))
    })?;
    if let Err(error) = fs::rename(&item.backup_path, &item.path) {
        return Err(if item.path.is_file() {
            cleanup_file(&recovery);
            failure(format!(
                "Could not restore {}: {error}",
                item.track.file_name
            ))
        } else {
            album_rollback_failure(error.to_string(), &item.backup_path, &recovery)
        });
    }
    match file_content_fingerprint(&item.path) {
        Ok(fingerprint) if fingerprint == item.original_fingerprint => {
            cleanup_file(&recovery);
            Ok(())
        }
        _ => Err(album_rollback_failure(
            format!(
                "Could not verify restored bytes for {}.",
                item.track.file_name
            ),
            &item.path,
            &recovery,
        )),
    }
}

fn album_tag_failure_result<F>(
    prepared: &[PreparedAlbumTagEdit],
    applied_count: usize,
    failed_index: usize,
    failure: String,
    current_needs_rollback: bool,
    current_recovery_required: bool,
    hook: &mut F,
) -> AlbumTagUpdateResult
where
    F: FnMut(AlbumBatchStage) -> Result<(), String>,
{
    let mut recovery_required = current_recovery_required;
    let mut track_results = Vec::with_capacity(prepared.len());
    let rollback_end = if current_needs_rollback {
        applied_count.saturating_add(1)
    } else {
        applied_count
    };
    let mut restored_indices = HashSet::new();
    let mut rollback_failures = HashMap::new();

    for index in (0..rollback_end).rev() {
        match rollback_prepared_album_tag_edit(index, &prepared[index], hook) {
            Ok(()) => {
                restored_indices.insert(index);
            }
            Err(error) => {
                recovery_required = true;
                rollback_failures.insert(index, error);
            }
        }
    }

    for (index, item) in prepared.iter().enumerate() {
        if index >= rollback_end {
            cleanup_file(&item.temp_path);
        }
        let rollback_failure = rollback_failures.get(&index);
        let status = if index == failed_index && current_recovery_required {
            "recovery_required"
        } else if restored_indices.contains(&index) {
            "rolled_back"
        } else if rollback_failure.is_some() {
            "recovery_required"
        } else if index == failed_index {
            "failed"
        } else {
            "not_attempted"
        };
        let message = if index == failed_index {
            if restored_indices.contains(&index) {
                format!("{failure} Original file restored and verified.")
            } else {
                rollback_failure
                    .map(|rollback| format!("{failure} {}", rollback.message))
                    .unwrap_or_else(|| failure.clone())
            }
        } else if restored_indices.contains(&index) {
            "Original file restored and verified.".to_owned()
        } else {
            rollback_failure
                .map(|rollback| rollback.message.clone())
                .unwrap_or_else(|| "Not written because the batch stopped.".to_owned())
        };
        let fallback_backup_path = (status == "recovery_required")
            .then(|| existing_recovery_path(&item.backup_path))
            .flatten();
        let fallback_recovery_path = (status == "recovery_required")
            .then(|| {
                existing_recovery_path(&item.temp_path)
                    .or_else(|| existing_recovery_path(&item.path))
            })
            .flatten();
        track_results.push(AlbumTagTrackResult {
            track_id: item.track.id.clone(),
            file_name: item.track.file_name.clone(),
            status: status.to_owned(),
            message,
            backup_path: rollback_failure
                .and_then(|rollback| rollback.backup_path.clone())
                .or(fallback_backup_path),
            recovery_path: rollback_failure
                .and_then(|rollback| rollback.recovery_path.clone())
                .or(fallback_recovery_path),
        });
    }

    AlbumTagUpdateResult {
        outcome: if recovery_required {
            "recovery_required".to_owned()
        } else {
            "rolled_back".to_owned()
        },
        summary: if recovery_required {
            "The batch failed and at least one original could not be restored automatically. Recovery paths are listed below.".to_owned()
        } else {
            "The batch failed. Every file already touched was restored and verified; the library cache was not changed.".to_owned()
        },
        updated_tracks: Vec::new(),
        track_results,
    }
}

fn replace_prepared_album_tag_edits<F, P>(
    prepared: &[PreparedAlbumTagEdit],
    hook: &mut F,
    progress: &mut P,
) -> Result<(), AlbumTagUpdateResult>
where
    F: FnMut(AlbumBatchStage) -> Result<(), String>,
    P: FnMut(usize, &str),
{
    for (index, item) in prepared.iter().enumerate() {
        if let Err(error) = hook(AlbumBatchStage::BeforeReplace(index)) {
            return Err(album_tag_failure_result(
                prepared, index, index, error, false, false, hook,
            ));
        }
        match file_content_fingerprint(&item.path) {
            Ok(fingerprint) if fingerprint == item.original_fingerprint => {}
            Ok(_) => {
                return Err(album_tag_failure_result(
                    prepared,
                    index,
                    index,
                    format!(
                        "{} changed outside Cassette before it could be written.",
                        item.track.file_name
                    ),
                    false,
                    false,
                    hook,
                ));
            }
            Err(error) => {
                return Err(album_tag_failure_result(
                    prepared,
                    index,
                    index,
                    format!(
                        "Could not revalidate {} immediately before writing: {error}",
                        item.track.file_name
                    ),
                    false,
                    false,
                    hook,
                ));
            }
        }
        if let Err(error) = retain_tag_backup(&item.path, &item.backup_path) {
            return Err(album_tag_failure_result(
                prepared,
                index,
                index,
                format!("Could not create retained backup: {error}"),
                false,
                false,
                hook,
            ));
        }
        if let Err(error) = fs::rename(&item.temp_path, &item.path) {
            let original_available = item.path.is_file();
            if original_available {
                cleanup_file(&item.backup_path);
            }
            return Err(album_tag_failure_result(
                prepared,
                index,
                index,
                format!("Could not install edited file: {error}"),
                false,
                !original_available,
                hook,
            ));
        }

        let verification = verify_tag_values(&item.path, &item.request, item.mask)
            .and_then(|()| hook(AlbumBatchStage::AfterReplace(index)));
        if let Err(error) = verification {
            return Err(album_tag_failure_result(
                prepared,
                index,
                index,
                format!("Edited file verification failed: {error}"),
                true,
                false,
                hook,
            ));
        }
        progress(index + 1, &item.track.file_name);
    }

    Ok(())
}

fn update_album_tags_batch_with_hook<F, P>(
    request: &UpdateAlbumTagsRequest,
    library: &Mutex<LibraryDatabase>,
    tag_writes: &Mutex<TagWriteState>,
    cover_art_dir: Option<PathBuf>,
    hook: &mut F,
    progress: &mut P,
) -> Result<AlbumTagUpdateResult, String>
where
    F: FnMut(AlbumBatchStage) -> Result<(), String>,
    P: FnMut(&str, usize, usize, Option<String>),
{
    validate_update_album_tags_request(request)?;
    let mask = album_tag_field_mask(request);
    let (tracks, roots) = {
        let library = library
            .lock()
            .map_err(|_| "Library cache is unavailable.".to_owned())?;
        let tracks = cached_album_tracks(&library, &request.album_id)?;
        (tracks, library.active_library_roots()?)
    };
    let mut editable_tracks = Vec::new();
    for track in tracks {
        let path = validated_cached_track_path(&track, &roots)
            .map_err(|error| format!("{}: {error}", track.file_name))?;
        let tagged_file =
            read_tagged_file(&path).map_err(|error| format!("{}: {error}", track.file_name))?;
        if tag_editing_assessment(&path, &tagged_file).plan.is_some() {
            editable_tracks.push(track);
        }
    }
    if editable_tracks.is_empty() {
        return Err(format!(
            "This album has no safely editable tracks. Supported formats are {SUPPORTED_TAG_FORMATS_LABEL}."
        ));
    }

    let total = editable_tracks.len();
    progress("preflight", 0, total, None);
    let mut canonical_paths = HashSet::new();
    let mut prepared = Vec::with_capacity(total);
    let mut guards = Vec::with_capacity(total);

    for (index, track) in editable_tracks.into_iter().enumerate() {
        let path = validated_cached_track_path(&track, &roots)
            .map_err(|error| format!("{}: {error}", track.file_name))?;
        let canonical_key = path.to_string_lossy().into_owned();
        if !canonical_paths.insert(canonical_key.clone()) {
            cleanup_prepared_album_tag_edits(&prepared);
            return Err(format!(
                "{} appears more than once in this album.",
                track.file_name
            ));
        }
        match TagWriteGuard::new(tag_writes, canonical_key) {
            Ok(guard) => guards.push(guard),
            Err(error) => {
                cleanup_prepared_album_tag_edits(&prepared);
                return Err(format!("{}: {error}", track.file_name));
            }
        }
        let file_name = track.file_name.clone();
        match prepare_album_tag_edit(track, path, request, mask) {
            Ok(item) => prepared.push(item),
            Err(error) => {
                cleanup_prepared_album_tag_edits(&prepared);
                return Err(format!("{file_name}: {error} No files were changed."));
            }
        }
        progress("preflight", index + 1, total, Some(file_name));
    }

    for item in &prepared {
        if file_content_fingerprint(&item.path)? != item.original_fingerprint {
            cleanup_prepared_album_tag_edits(&prepared);
            return Err(format!(
                "{} changed while the batch was being prepared. No files were changed.",
                item.track.file_name
            ));
        }
    }

    if let Err(error) = hook(AlbumBatchStage::BeforeBatchReplace(
        prepared.iter().map(|item| item.path.clone()).collect(),
    )) {
        cleanup_prepared_album_tag_edits(&prepared);
        return Err(format!(
            "Could not prepare playback for album tag replacement: {error} No files were changed."
        ));
    }

    progress("writing", 0, total, None);
    if let Err(result) =
        replace_prepared_album_tag_edits(&prepared, hook, &mut |completed, file_name| {
            progress("writing", completed, total, Some(file_name.to_owned()));
        })
    {
        progress("failed", 0, total, None);
        return Ok(result);
    }

    let scanned_at = unix_timestamp();
    let mut updated_tracks = Vec::with_capacity(total);
    for item in &prepared {
        match rescan_single_track_after_tag_write(
            &item.path,
            scanned_at,
            cover_art_dir.clone(),
            item.track.cover_art_path.clone(),
        ) {
            Ok(mut track) => {
                // `validated_cached_track_path` intentionally returns a canonical path for
                // writes. On Windows that path can gain a `\\?\` prefix, but the cached path
                // is the stable track identity used by favorites, playlists, and history.
                track.id = item.track.id.clone();
                track.file_path = item.track.file_path.clone();
                updated_tracks.push(track);
            }
            Err(error) => {
                let result = album_tag_failure_result(
                    &prepared,
                    prepared.len(),
                    prepared.len().saturating_sub(1),
                    format!("Could not refresh edited metadata: {error}"),
                    false,
                    false,
                    hook,
                );
                progress("failed", 0, total, None);
                return Ok(result);
            }
        }
    }

    let cache_update = library
        .lock()
        .map_err(|_| "Library cache is unavailable.".to_owned())?
        .update_cached_tracks(&mut updated_tracks);
    if let Err(error) = cache_update {
        let result = album_tag_failure_result(
            &prepared,
            prepared.len(),
            prepared.len().saturating_sub(1),
            format!("Could not refresh the library cache: {error}"),
            false,
            false,
            hook,
        );
        progress("failed", 0, total, None);
        return Ok(result);
    }

    let track_results = prepared
        .iter()
        .map(|item| AlbumTagTrackResult {
            track_id: item.track.id.clone(),
            file_name: item.track.file_name.clone(),
            status: "updated".to_owned(),
            message: "Tags written and verified.".to_owned(),
            backup_path: None,
            recovery_path: None,
        })
        .collect();
    for item in &prepared {
        cleanup_file(&item.backup_path);
    }
    drop(guards);
    progress("complete", total, total, None);

    Ok(AlbumTagUpdateResult {
        outcome: "success".to_owned(),
        summary: format!(
            "Updated and verified {total} track{}.",
            if total == 1 { "" } else { "s" }
        ),
        updated_tracks,
        track_results,
    })
}

struct TagWriteGuard<'a> {
    state: &'a Mutex<TagWriteState>,
    path: String,
}

impl<'a> TagWriteGuard<'a> {
    fn new(state: &'a Mutex<TagWriteState>, path: String) -> Result<Self, String> {
        let mut writes = state
            .lock()
            .map_err(|_| "Tag writer state is unavailable.".to_owned())?;

        if !writes.active_paths.insert(path.clone()) {
            return Err("This track is already being edited.".to_owned());
        }

        Ok(Self { state, path })
    }
}

impl Drop for TagWriteGuard<'_> {
    fn drop(&mut self) {
        if let Ok(mut writes) = self.state.lock() {
            writes.active_paths.remove(&self.path);
        }
    }
}

fn validate_update_track_tags_request(request: &UpdateTrackTagsRequest) -> Result<(), String> {
    if request.track_id.trim().is_empty() {
        return Err("Track is not in the library cache.".to_owned());
    }

    if matches!(request.year, Some(0)) {
        return Err("Year must be blank or a positive integer.".to_owned());
    }

    if matches!(request.track_number, Some(0)) {
        return Err(
            "Track number must be blank or an integer greater than or equal to 1.".to_owned(),
        );
    }

    if matches!(request.disc_number, Some(0)) {
        return Err(
            "Disc number must be blank or an integer greater than or equal to 1.".to_owned(),
        );
    }

    Ok(())
}

fn validated_cached_track_path(track: &Track, roots: &[PathBuf]) -> Result<PathBuf, String> {
    let target_path = PathBuf::from(&track.file_path);

    if target_path.is_dir() {
        return Err("Selected track is a directory.".to_owned());
    }

    if !is_supported_audio_file(&target_path) {
        return Err("Tag editing is not currently supported for this file format.".to_owned());
    }

    let canonical_target = target_path.canonicalize().map_err(|error| {
        if error.kind() == io::ErrorKind::NotFound {
            "Selected track no longer exists.".to_owned()
        } else {
            format!("Could not verify selected track: {error}")
        }
    })?;

    if !roots
        .iter()
        .filter_map(|root| root.canonicalize().ok())
        .any(|root| canonical_path_is_within_root(&canonical_target, &root))
    {
        return Err("Selected track is outside the active library folders.".to_owned());
    }

    let metadata = fs::metadata(&canonical_target)
        .map_err(|error| format!("Could not read selected track: {error}"))?;

    if !metadata.is_file() {
        return Err("Selected track is not a file.".to_owned());
    }

    Ok(canonical_target)
}

fn canonical_path_is_within_root(target: &Path, root: &Path) -> bool {
    target.starts_with(root)
}

fn read_tagged_file(path: &Path) -> Result<lofty::file::TaggedFile, String> {
    Probe::open(path)
        .and_then(|probe| probe.guess_file_type().map_err(Into::into))
        .and_then(|probe| probe.read())
        .map_err(|error| format!("Could not read audio tags: {error}"))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TagWritePlan {
    FlacVorbis,
    MpegId3 {
        use_id3v23: bool,
    },
    OggVorbis,
    OpusVorbis,
    WavId3 {
        use_id3v23: bool,
        uppercase_chunk: bool,
    },
    Mp4Ilst,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct TagEditingAssessment {
    detected_format: String,
    plan: Option<TagWritePlan>,
    unsupported_reason: Option<String>,
}

fn detected_tag_format_label(file_type: FileType) -> &'static str {
    match file_type {
        FileType::Flac => "FLAC",
        FileType::Mpeg => "MP3",
        FileType::Vorbis => "Ogg/Vorbis",
        FileType::Opus => "Opus",
        FileType::Wav => "WAV",
        FileType::Mp4 => "M4A/AAC",
        FileType::Aac => "raw AAC/ADTS",
        _ => "unsupported audio container",
    }
}

fn id3_write_plan(
    version: Id3v2Version,
    wav: bool,
    uppercase_chunk: bool,
) -> Result<TagWritePlan, String> {
    if version == Id3v2Version::V2 {
        return Err(
            "ID3v2.2 is kept read-only because writing it would convert the existing tag version."
                .to_owned(),
        );
    }

    let use_id3v23 = version == Id3v2Version::V3;
    Ok(if wav {
        TagWritePlan::WavId3 {
            use_id3v23,
            uppercase_chunk,
        }
    } else {
        TagWritePlan::MpegId3 { use_id3v23 }
    })
}

fn wav_id3_chunk_is_uppercase(path: &Path) -> Result<bool, String> {
    let mut file =
        fs::File::open(path).map_err(|error| format!("Could not inspect WAV chunks: {error}"))?;
    let length = file
        .metadata()
        .map_err(|error| format!("Could not inspect WAV size: {error}"))?
        .len();
    let mut header = [0_u8; 12];
    file.read_exact(&mut header)
        .map_err(|error| format!("Could not read WAV header: {error}"))?;
    if &header[..4] != b"RIFF" || &header[8..12] != b"WAVE" {
        return Err("The file is not a valid RIFF/WAVE container.".to_owned());
    }

    let mut offset = 12_u64;
    while offset.checked_add(8).is_some_and(|end| end <= length) {
        file.seek(SeekFrom::Start(offset))
            .map_err(|error| format!("Could not seek to WAV chunk: {error}"))?;
        let mut chunk = [0_u8; 8];
        file.read_exact(&mut chunk)
            .map_err(|error| format!("Could not read WAV chunk: {error}"))?;
        let id = &chunk[..4];
        let size = u32::from_le_bytes(chunk[4..8].try_into().unwrap()) as u64;
        if id == b"ID3 " {
            return Ok(true);
        }
        if id == b"id3 " {
            return Ok(false);
        }
        let padded = size + (size & 1);
        offset = offset
            .checked_add(8)
            .and_then(|value| value.checked_add(padded))
            .ok_or_else(|| {
                "WAV chunk sizes overflowed while inspecting the tag container.".to_owned()
            })?;
        if offset > length {
            return Err("WAV chunk exceeds the file size.".to_owned());
        }
    }

    if offset != length {
        return Err("Unparsed WAV trailer would make tag editing unsafe.".to_owned());
    }
    Ok(true)
}

fn tag_editing_assessment(
    path: &Path,
    tagged_file: &lofty::file::TaggedFile,
) -> TagEditingAssessment {
    let file_type = tagged_file.file_type();
    let detected_format = detected_tag_format_label(file_type).to_owned();
    let assessment = match file_type {
        FileType::Flac => Some(Ok(TagWritePlan::FlacVorbis)),
        FileType::Vorbis => Some(Ok(TagWritePlan::OggVorbis)),
        FileType::Opus => Some(Ok(TagWritePlan::OpusVorbis)),
        FileType::Mp4 => Some(Ok(TagWritePlan::Mp4Ilst)),
        FileType::Mpeg => {
            if tagged_file.contains_tag_type(TagType::Id3v2) {
                let result = fs::File::open(path)
                    .map_err(|error| format!("Could not inspect MP3 tags: {error}"))
                    .and_then(|mut file| {
                        MpegFile::read_from(&mut file, ParseOptions::new())
                            .map_err(|error| format!("Could not inspect MP3 tags: {error}"))
                    })
                    .and_then(|file| {
                        file.id3v2()
                            .ok_or_else(|| "Could not locate the existing MP3 ID3v2 tag.".to_owned())
                            .and_then(|tag| id3_write_plan(tag.original_version(), false, true))
                    });
                Some(result)
            } else if tagged_file.contains_tag() {
                Some(Err(
                    "This MP3 has only ID3v1/APEv2 metadata. It remains read-only so Cassette does not add or convert a different tag format."
                        .to_owned(),
                ))
            } else {
                Some(Ok(TagWritePlan::MpegId3 { use_id3v23: false }))
            }
        }
        FileType::Wav => {
            if tagged_file.contains_tag_type(TagType::Id3v2) {
                let result = fs::File::open(path)
                    .map_err(|error| format!("Could not inspect WAV tags: {error}"))
                    .and_then(|mut file| {
                        WavFile::read_from(&mut file, ParseOptions::new())
                            .map_err(|error| format!("Could not inspect WAV tags: {error}"))
                    })
                    .and_then(|file| {
                        let version = file
                            .id3v2()
                            .ok_or_else(|| "Could not locate the existing WAV ID3v2 tag.".to_owned())?
                            .original_version();
                        let uppercase = wav_id3_chunk_is_uppercase(path)?;
                        id3_write_plan(version, true, uppercase)
                    });
                Some(result)
            } else if tagged_file.contains_tag_type(TagType::RiffInfo) {
                Some(Err(
                    "This WAV uses RIFF INFO metadata without ID3v2. It remains read-only because the shared editor fields cannot be represented without adding a different tag format."
                        .to_owned(),
                ))
            } else {
                Some(Ok(TagWritePlan::WavId3 {
                    use_id3v23: false,
                    uppercase_chunk: true,
                }))
            }
        }
        FileType::Aac => Some(Err(
            "Raw AAC/ADTS is not one of Cassette's six library formats; M4A/AAC editing applies to AAC audio in an M4A container."
                .to_owned(),
        )),
        _ => None,
    };

    match assessment {
        Some(Ok(plan)) => match fs::metadata(path) {
            Ok(metadata) if metadata.permissions().readonly() => TagEditingAssessment {
                detected_format,
                plan: None,
                unsupported_reason: Some("This audio file is read-only.".to_owned()),
            },
            Ok(_) => TagEditingAssessment {
                detected_format,
                plan: Some(plan),
                unsupported_reason: None,
            },
            Err(error) => TagEditingAssessment {
                detected_format,
                plan: None,
                unsupported_reason: Some(format!("Could not inspect file permissions: {error}")),
            },
        },
        Some(Err(reason)) => TagEditingAssessment {
            detected_format,
            plan: None,
            unsupported_reason: Some(reason),
        },
        None => TagEditingAssessment {
            detected_format,
            plan: None,
            unsupported_reason: Some(format!(
                "Tag editing is available only for {SUPPORTED_TAG_FORMATS_LABEL}."
            )),
        },
    }
}

fn track_tag_values_from_file(tagged_file: &lofty::file::TaggedFile) -> TrackTagValues {
    let tag = tagged_file
        .primary_tag()
        .or_else(|| tagged_file.first_tag());

    TrackTagValues {
        title: tag.and_then(|tag| clean_text(tag.title().map(|value| value.into_owned()))),
        artist: tag.and_then(|tag| clean_text(tag.artist().map(|value| value.into_owned()))),
        album: tag.and_then(|tag| clean_text(tag.album().map(|value| value.into_owned()))),
        album_artist: tag.and_then(album_artist),
        genre: raw_genres_for_editor(tagged_file),
        year: tag.and_then(|tag| tag.date().map(|date| date.year)),
        track_number: tag.and_then(Accessor::track),
        disc_number: tag.and_then(Accessor::disk),
    }
}

fn raw_genres_for_editor(tagged_file: &lofty::file::TaggedFile) -> Option<String> {
    let genres = tagged_file
        .primary_tag()
        .into_iter()
        .chain(tagged_file.tags().iter())
        .flat_map(|tag| tag.get_strings(ItemKey::Genre))
        .flat_map(split_genres)
        .collect::<Vec<_>>();
    let genres = normalize_genres_without_unknown(genres);

    if genres.is_empty() {
        None
    } else {
        Some(genres.join("; "))
    }
}

fn normalize_genres_without_unknown(genres: Vec<String>) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut normalized = Vec::new();

    for genre in genres {
        let Some(genre) = clean_text(Some(genre)) else {
            continue;
        };
        let key = genre.to_lowercase();

        if seen.insert(key) {
            normalized.push(genre);
        }
    }

    normalized
}

fn genre_override_active_for_values(
    values: &TrackTagValues,
    track: &Track,
    assignments: &GenreAssignmentMaps,
) -> bool {
    let raw_track = Track {
        genres: values
            .genre
            .as_deref()
            .map(split_genres)
            .unwrap_or_default(),
        album: values.album.clone(),
        album_artist: values.album_artist.clone(),
        artist: values.artist.clone(),
        ..track.clone()
    };

    assignments
        .albums
        .contains_key(&album_key_for_track(&raw_track))
        || assignments
            .artists
            .contains_key(&artist_key_for_track(&raw_track))
}

#[cfg(test)]
fn update_track_tags_file(path: &Path, request: &UpdateTrackTagsRequest) -> Result<(), String> {
    update_track_tags_file_masked(path, request, TagFieldMask::all())
}

#[cfg(test)]
fn update_track_tags_file_masked(
    path: &Path,
    request: &UpdateTrackTagsRequest,
    mask: TagFieldMask,
) -> Result<(), String> {
    update_track_tags_file_masked_with_hook(path, request, mask, &mut |_| Ok(()))
}

fn update_track_tags_file_masked_with_hook<F>(
    path: &Path,
    request: &UpdateTrackTagsRequest,
    mask: TagFieldMask,
    hook: &mut F,
) -> Result<(), String>
where
    F: FnMut(TagWriteStage) -> Result<(), String>,
{
    validate_update_track_tags_request(request)?;
    if !mask.any() {
        return Err("Choose at least one tag field to change.".to_owned());
    }
    let tagged_file = read_tagged_file(path)?;
    let assessment = tag_editing_assessment(path, &tagged_file);
    if assessment.plan.is_none() {
        return Err(assessment
            .unsupported_reason
            .unwrap_or_else(|| "This tag container is not safely writable.".to_owned()));
    }

    safe_update_track_tags_masked_with_hook(path, request, mask, hook)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TagWriteStage {
    AfterTemporaryVerification,
    AfterBackupCreated,
    BeforeEditedFileBecomesFinal,
    DuringFinalVerification,
    BeforeBackupRestore,
}

#[cfg(test)]
fn safe_update_track_tags_with_hook<F>(
    path: &Path,
    request: &UpdateTrackTagsRequest,
    hook: &mut F,
) -> Result<(), String>
where
    F: FnMut(TagWriteStage) -> Result<(), String>,
{
    safe_update_track_tags_masked_with_hook(path, request, TagFieldMask::all(), hook)
}

fn safe_update_track_tags_masked_with_hook<F>(
    path: &Path,
    request: &UpdateTrackTagsRequest,
    mask: TagFieldMask,
    hook: &mut F,
) -> Result<(), String>
where
    F: FnMut(TagWriteStage) -> Result<(), String>,
{
    let original_metadata =
        fs::metadata(path).map_err(|error| format!("Could not read selected track: {error}"))?;
    let original_fingerprint = file_content_fingerprint(path)?;
    let original_audio = audio_payload_fingerprint(path)?;
    let original_unrelated = unrelated_tag_snapshot(path, mask)?;

    if original_metadata.permissions().readonly() {
        return Err("Selected track is read-only.".to_owned());
    }

    let temp_path = unique_sidecar_path(path, "tmp")?;
    let backup_path = unique_sidecar_path(path, "backup")?;

    if let Err(error) = fs::copy(path, &temp_path) {
        cleanup_file(&temp_path);
        return Err(format!("Could not create safe editing copy: {error}"));
    }

    if let Err(error) = fs::set_permissions(&temp_path, original_metadata.permissions()) {
        cleanup_file(&temp_path);
        return Err(format!("Could not preserve file permissions: {error}"));
    }

    if let Err(error) = write_tags_to_temp_file(&temp_path, request, mask) {
        cleanup_file(&temp_path);
        return Err(error);
    }

    if let Err(error) = sync_file(&temp_path) {
        cleanup_file(&temp_path);
        return Err(format!("Could not flush edited tags: {error}"));
    }

    if let Err(error) = verify_tag_values(&temp_path, request, mask) {
        cleanup_file(&temp_path);
        return Err(error);
    }

    let preservation_result = audio_payload_fingerprint(&temp_path)
        .and_then(|audio| {
            if audio == original_audio {
                Ok(())
            } else {
                Err("Audio payload changed during tag writing; the original file was preserved.".to_owned())
            }
        })
        .and_then(|()| {
            if unrelated_tag_snapshot(&temp_path, mask)? == original_unrelated {
                Ok(())
            } else {
                Err("Unselected metadata changed during tag writing; the original file was preserved.".to_owned())
            }
        });
    if let Err(error) = preservation_result {
        cleanup_file(&temp_path);
        return Err(error);
    }

    if let Err(error) = hook(TagWriteStage::AfterTemporaryVerification) {
        cleanup_file(&temp_path);
        return Err(format!(
            "Safe replacement stopped after temporary verification: {error}"
        ));
    }

    if file_content_fingerprint(path)? != original_fingerprint {
        cleanup_file(&temp_path);
        return Err(
            "Selected track changed outside Cassette while the edit was being prepared; no Cassette changes were installed."
                .to_owned(),
        );
    }

    replace_original_with_verified_temp(path, &temp_path, &backup_path, request, mask, hook)
}

fn write_tags_to_temp_file(
    path: &Path,
    request: &UpdateTrackTagsRequest,
    mask: TagFieldMask,
) -> Result<(), String> {
    let tagged_file = read_tagged_file(path)?;
    let assessment = tag_editing_assessment(path, &tagged_file);
    let plan = assessment.plan.ok_or_else(|| {
        assessment
            .unsupported_reason
            .unwrap_or_else(|| "This tag container is not safely writable.".to_owned())
    })?;

    match plan {
        TagWritePlan::FlacVorbis => write_tags_to_flac(path, request, mask),
        TagWritePlan::MpegId3 { use_id3v23 } => write_tags_to_mpeg(path, request, mask, use_id3v23),
        TagWritePlan::OggVorbis => write_tags_to_ogg_vorbis(path, request, mask),
        TagWritePlan::OpusVorbis => write_tags_to_ogg_opus(path, request, mask),
        TagWritePlan::WavId3 {
            use_id3v23,
            uppercase_chunk,
        } => write_tags_to_wav(path, request, mask, use_id3v23, uppercase_chunk),
        TagWritePlan::Mp4Ilst => write_tags_to_mp4(path, request, mask),
    }
}

fn id3_write_options(use_id3v23: bool) -> WriteOptions {
    WriteOptions::default()
        .use_id3v23(use_id3v23)
        .lossy_text_encoding(false)
}

fn apply_generic_tag_update_request(
    tag: &mut Tag,
    request: &UpdateTrackTagsRequest,
    mask: TagFieldMask,
) {
    if mask.title {
        set_or_remove_generic_text(tag, ItemKey::TrackTitle, request.title.as_deref());
    }
    if mask.artist {
        set_or_remove_generic_text(tag, ItemKey::TrackArtist, request.artist.as_deref());
    }
    if mask.album {
        set_or_remove_generic_text(tag, ItemKey::AlbumTitle, request.album.as_deref());
    }
    if mask.album_artist {
        set_or_remove_generic_text(tag, ItemKey::AlbumArtist, request.album_artist.as_deref());
        tag.remove_key(ItemKey::AlbumArtists);
    }
    if mask.genre {
        set_or_remove_generic_text(tag, ItemKey::Genre, request.genre.as_deref());
    }
    if mask.year {
        if let Some(year) = request.year {
            let mut timestamp = tag.date().unwrap_or_default();
            timestamp.year = year;
            tag.set_date(timestamp);
        } else {
            tag.remove_date();
        }
    }
    if mask.track_number {
        if let Some(track_number) = request.track_number {
            tag.set_track(track_number);
        } else {
            tag.remove_track();
        }
    }
    if mask.disc_number {
        if let Some(disc_number) = request.disc_number {
            tag.set_disk(disc_number);
        } else {
            tag.remove_disk();
        }
    }
}

fn set_or_remove_generic_text(tag: &mut Tag, key: ItemKey, value: Option<&str>) {
    if let Some(value) = normalized_request_text(value) {
        tag.insert_text(key, value);
    } else {
        tag.remove_key(key);
    }
}

fn write_tags_to_mpeg(
    path: &Path,
    request: &UpdateTrackTagsRequest,
    mask: TagFieldMask,
    use_id3v23: bool,
) -> Result<(), String> {
    let mut input = fs::File::open(path)
        .map_err(|error| format!("Could not open MP3 for tag editing: {error}"))?;
    let mut file = MpegFile::read_from(&mut input, ParseOptions::new())
        .map_err(|error| format!("Could not read MP3 tags: {error}"))?;
    drop(input);
    let id3 = file.id3v2_mut().map(std::mem::take).unwrap_or_default();
    let (remainder, mut tag) = id3.split_tag();
    apply_generic_tag_update_request(&mut tag, request, mask);
    let id3: Id3v2Tag = remainder.merge_tag(tag);
    id3.save_to_path(path, id3_write_options(use_id3v23))
        .map_err(|error| format!("Could not write MP3 ID3v2 tags: {error}"))
}

fn write_tags_to_ogg_vorbis(
    path: &Path,
    request: &UpdateTrackTagsRequest,
    mask: TagFieldMask,
) -> Result<(), String> {
    let mut input = fs::File::open(path)
        .map_err(|error| format!("Could not open Ogg/Vorbis for tag editing: {error}"))?;
    let mut file = VorbisFile::read_from(&mut input, ParseOptions::new())
        .map_err(|error| format!("Could not read Ogg/Vorbis tags: {error}"))?;
    drop(input);
    let tag = file.vorbis_comments_mut();
    apply_vorbis_tag_update_request(tag, request, mask);
    tag.save_to_path(path, WriteOptions::default())
        .map_err(|error| format!("Could not write Ogg/Vorbis tags: {error}"))
}

fn write_tags_to_ogg_opus(
    path: &Path,
    request: &UpdateTrackTagsRequest,
    mask: TagFieldMask,
) -> Result<(), String> {
    let mut input = fs::File::open(path)
        .map_err(|error| format!("Could not open Opus for tag editing: {error}"))?;
    let mut file = OpusFile::read_from(&mut input, ParseOptions::new())
        .map_err(|error| format!("Could not read Opus tags: {error}"))?;
    drop(input);
    let tag = file.vorbis_comments_mut();
    apply_vorbis_tag_update_request(tag, request, mask);
    tag.save_to_path(path, WriteOptions::default())
        .map_err(|error| format!("Could not write Opus tags: {error}"))
}

fn write_tags_to_wav(
    path: &Path,
    request: &UpdateTrackTagsRequest,
    mask: TagFieldMask,
    use_id3v23: bool,
    uppercase_chunk: bool,
) -> Result<(), String> {
    let mut input = fs::File::open(path)
        .map_err(|error| format!("Could not open WAV for tag editing: {error}"))?;
    let mut file = WavFile::read_from(&mut input, ParseOptions::new())
        .map_err(|error| format!("Could not read WAV tags: {error}"))?;
    drop(input);
    let id3 = file.id3v2_mut().map(std::mem::take).unwrap_or_default();
    let (remainder, mut tag) = id3.split_tag();
    apply_generic_tag_update_request(&mut tag, request, mask);
    let id3: Id3v2Tag = remainder.merge_tag(tag);
    id3.save_to_path(
        path,
        id3_write_options(use_id3v23).uppercase_id3v2_chunk(uppercase_chunk),
    )
    .map_err(|error| format!("Could not write WAV ID3v2 tags: {error}"))
}

fn write_tags_to_mp4(
    path: &Path,
    request: &UpdateTrackTagsRequest,
    mask: TagFieldMask,
) -> Result<(), String> {
    let mut input = fs::File::open(path)
        .map_err(|error| format!("Could not open M4A for tag editing: {error}"))?;
    let mut file = Mp4File::read_from(&mut input, ParseOptions::new())
        .map_err(|error| format!("Could not read M4A tags: {error}"))?;
    drop(input);
    let ilst = file.ilst_mut().map(std::mem::take).unwrap_or_default();
    let (remainder, mut tag) = ilst.split_tag();
    apply_generic_tag_update_request(&mut tag, request, mask);
    let ilst: Ilst = remainder.merge_tag(tag);
    ilst.save_to_path(path, WriteOptions::default())
        .map_err(|error| format!("Could not write M4A tags: {error}"))
}

fn write_tags_to_flac(
    path: &Path,
    request: &UpdateTrackTagsRequest,
    mask: TagFieldMask,
) -> Result<(), String> {
    let mut input = fs::File::open(path)
        .map_err(|error| format!("Could not open FLAC for tag editing: {error}"))?;
    let mut flac = FlacFile::read_from(&mut input, ParseOptions::new())
        .map_err(|error| format!("Could not read FLAC tags: {error}"))?;
    drop(input);

    if flac.vorbis_comments().is_none() {
        flac.set_vorbis_comments(VorbisComments::new());
    }
    let tag = flac
        .vorbis_comments_mut()
        .ok_or_else(|| "Could not prepare writable FLAC tag container.".to_owned())?;
    apply_vorbis_tag_update_request(tag, request, mask);
    flac.save_to_path(path, WriteOptions::default())
        .map_err(|error| format!("Could not write FLAC tags: {error}"))
}

fn apply_vorbis_tag_update_request(
    tag: &mut VorbisComments,
    request: &UpdateTrackTagsRequest,
    mask: TagFieldMask,
) {
    if mask.title {
        set_or_remove_vorbis_text(tag, "TITLE", request.title.as_deref());
    }
    if mask.artist {
        set_or_remove_vorbis_text(tag, "ARTIST", request.artist.as_deref());
    }
    if mask.album {
        set_or_remove_vorbis_text(tag, "ALBUM", request.album.as_deref());
    }
    if mask.album_artist {
        set_or_remove_vorbis_text(tag, "ALBUMARTIST", request.album_artist.as_deref());
        drop(tag.remove("ALBUMARTISTS"));
    }
    if mask.genre {
        set_or_remove_vorbis_text(tag, "GENRE", request.genre.as_deref());
    }

    if mask.year {
        if let Some(year) = request.year {
            let mut timestamp = tag.date().unwrap_or_default();
            timestamp.year = year;
            tag.set_date(timestamp);
        } else {
            tag.remove_date();
        }
    }

    if mask.track_number {
        if let Some(track_number) = request.track_number {
            tag.set_track(track_number);
        } else {
            tag.remove_track();
        }
    }

    if mask.disc_number {
        if let Some(disc_number) = request.disc_number {
            tag.set_disk(disc_number);
        } else {
            tag.remove_disk();
        }
    }
}

fn set_or_remove_vorbis_text(tag: &mut VorbisComments, key: &str, value: Option<&str>) {
    if let Some(value) = normalized_request_text(value) {
        tag.insert(key.to_owned(), value);
    } else {
        drop(tag.remove(key));
    }
}

fn normalized_request_text(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

fn verify_tag_values(
    path: &Path,
    request: &UpdateTrackTagsRequest,
    mask: TagFieldMask,
) -> Result<(), String> {
    let tagged_file = read_tagged_file(path)?;
    let actual = track_tag_values_from_file(&tagged_file);
    let expected = TrackTagValues {
        title: normalized_request_text(request.title.as_deref()),
        artist: normalized_request_text(request.artist.as_deref()),
        album: normalized_request_text(request.album.as_deref()),
        album_artist: normalized_request_text(request.album_artist.as_deref()),
        genre: normalized_request_text(request.genre.as_deref()),
        year: request.year,
        track_number: request.track_number,
        disc_number: request.disc_number,
    };

    if masked_tag_values_match(&actual, &expected, mask) {
        Ok(())
    } else {
        Err("Tag verification failed after writing.".to_owned())
    }
}

fn masked_tag_values_match(
    actual: &TrackTagValues,
    expected: &TrackTagValues,
    mask: TagFieldMask,
) -> bool {
    (!mask.title
        || normalize_optional_text(actual.title.as_deref())
            == normalize_optional_text(expected.title.as_deref()))
        && (!mask.artist
            || normalize_optional_text(actual.artist.as_deref())
                == normalize_optional_text(expected.artist.as_deref()))
        && (!mask.album
            || normalize_optional_text(actual.album.as_deref())
                == normalize_optional_text(expected.album.as_deref()))
        && (!mask.album_artist
            || normalize_optional_text(actual.album_artist.as_deref())
                == normalize_optional_text(expected.album_artist.as_deref()))
        && (!mask.genre
            || normalize_optional_genre(actual.genre.as_deref())
                == normalize_optional_genre(expected.genre.as_deref()))
        && (!mask.year || actual.year == expected.year)
        && (!mask.track_number || actual.track_number == expected.track_number)
        && (!mask.disc_number || actual.disc_number == expected.disc_number)
}

#[cfg(test)]
fn tag_values_match(actual: &TrackTagValues, expected: &TrackTagValues) -> bool {
    normalize_optional_text(actual.title.as_deref())
        == normalize_optional_text(expected.title.as_deref())
        && normalize_optional_text(actual.artist.as_deref())
            == normalize_optional_text(expected.artist.as_deref())
        && normalize_optional_text(actual.album.as_deref())
            == normalize_optional_text(expected.album.as_deref())
        && normalize_optional_text(actual.album_artist.as_deref())
            == normalize_optional_text(expected.album_artist.as_deref())
        && normalize_optional_genre(actual.genre.as_deref())
            == normalize_optional_genre(expected.genre.as_deref())
        && actual.year == expected.year
        && actual.track_number == expected.track_number
        && actual.disc_number == expected.disc_number
}

fn normalize_optional_text(value: Option<&str>) -> Option<String> {
    normalized_request_text(value)
}

fn normalize_optional_genre(value: Option<&str>) -> Option<String> {
    let genres = value
        .map(split_genres)
        .map(normalize_genres_without_unknown)
        .unwrap_or_default();

    if genres.is_empty() {
        None
    } else {
        Some(genres.join("; "))
    }
}

fn sync_file(path: &Path) -> io::Result<()> {
    fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)?
        .sync_all()
}

fn replace_original_with_verified_temp<F>(
    original_path: &Path,
    temp_path: &Path,
    backup_path: &Path,
    request: &UpdateTrackTagsRequest,
    mask: TagFieldMask,
    hook: &mut F,
) -> Result<(), String>
where
    F: FnMut(TagWriteStage) -> Result<(), String>,
{
    if let Err(error) = retain_tag_backup(original_path, backup_path) {
        cleanup_file(temp_path);
        return Err(format!("Could not create a retained backup: {error}"));
    }

    let replacement = hook(TagWriteStage::AfterBackupCreated)
        .and_then(|()| hook(TagWriteStage::BeforeEditedFileBecomesFinal))
        .and_then(|()| fs::rename(temp_path, original_path).map_err(|error| error.to_string()));
    if let Err(error) = replacement {
        cleanup_file(temp_path);
        if original_path.is_file() {
            cleanup_file(backup_path);
            return Err(format!("Could not replace the original file: {error}"));
        }
        return Err(format!(
            "Could not replace the original file: {error}. Backup remains at {}.",
            backup_path.display()
        ));
    }

    let final_verification = hook(TagWriteStage::DuringFinalVerification)
        .and_then(|()| verify_tag_values(original_path, request, mask));
    if let Err(error) = final_verification {
        return match restore_backup_after_failed_replacement(original_path, backup_path, hook) {
            Ok(()) => Err(format!("Final tag verification failed; original was restored: {error}")),
            Err(restore_error) => Err(format!(
                "Final tag verification failed and automatic restore failed: {error}; restore error: {restore_error}"
            )),
        };
    }

    cleanup_file(backup_path);

    Ok(())
}

fn restore_backup_rename<F>(
    backup_path: &Path,
    original_path: &Path,
    hook: &mut F,
) -> Result<(), String>
where
    F: FnMut(TagWriteStage) -> Result<(), String>,
{
    hook(TagWriteStage::BeforeBackupRestore)?;
    fs::rename(backup_path, original_path).map_err(|error| error.to_string())
}

fn restore_backup_after_failed_replacement<F>(
    original_path: &Path,
    backup_path: &Path,
    hook: &mut F,
) -> Result<(), String>
where
    F: FnMut(TagWriteStage) -> Result<(), String>,
{
    restore_backup_rename(backup_path, original_path, hook).map_err(|error| {
        format!(
            "Backup remains at {}; edited file remains at {}: {error}",
            backup_path.display(),
            original_path.display(),
        )
    })
}

fn retain_tag_backup(original_path: &Path, backup_path: &Path) -> io::Result<()> {
    // Keep the original path intact until a single replacement of the directory entry.
    if fs::hard_link(original_path, backup_path).is_ok() {
        return Ok(());
    }

    let mut original = fs::File::open(original_path)?;
    let permissions = original.metadata()?.permissions();
    let mut backup = fs::File::create_new(backup_path)?;
    let result = io::copy(&mut original, &mut backup)
        .and_then(|_| backup.set_permissions(permissions))
        .and_then(|()| backup.sync_all());
    drop(backup);
    if result.is_err() {
        cleanup_file(backup_path);
    }
    result
}

fn unique_sidecar_path(original_path: &Path, kind: &str) -> Result<PathBuf, String> {
    let parent = original_path
        .parent()
        .ok_or_else(|| "Selected track has no parent folder.".to_owned())?;
    let extension = original_path
        .extension()
        .and_then(|extension| extension.to_str())
        .unwrap_or("audio");
    let id = uuid::Uuid::new_v4();
    Ok(parent.join(format!(".cassette-tag-{id}.{kind}.{extension}")))
}

fn tag_sidecar(path: &Path) -> Option<(Option<&str>, &str)> {
    let name = path.file_name()?.to_str()?;
    let (stem, _) = name.rsplit_once('.')?;
    let (id, kind) = stem.rsplit_once('.')?;
    if !matches!(kind, "tmp" | "backup" | "failed") {
        return None;
    }
    if let Some(uuid) = id.strip_prefix(".cassette-tag-") {
        return uuid::Uuid::parse_str(uuid).ok().map(|_| (None, kind));
    }
    let (original, nonce) = id.strip_prefix('.')?.rsplit_once(".cassette-")?;
    let (time, attempt) = nonce.split_once('-')?;
    time.parse::<u128>().ok()?;
    attempt.parse::<u32>().ok()?;
    Some((Some(original), kind))
}

fn cleanup_file(path: &Path) {
    if path.exists() {
        let _ = fs::remove_file(path);
    }
}

fn rescan_single_track_after_tag_write(
    path: &Path,
    scanned_at: i64,
    cover_art_dir: Option<PathBuf>,
    previous_cover_art_path: Option<String>,
) -> Result<Track, String> {
    let Some((mut track, embedded_cover_art)) = track_from_path(path.to_path_buf(), scanned_at)
    else {
        return Err(
            "Tags were written, but Cassette could not rescan the updated file.".to_owned(),
        );
    };
    let album_art_key = album_art_key_for_track(&track, path);
    track.cover_art_path = cover_art_candidate(
        cover_art_dir.as_deref(),
        &album_art_key,
        path,
        embedded_cover_art.as_ref(),
    )
    .map(|cover_art| cover_art.path)
    .or(previous_cover_art_path);

    Ok(track)
}

fn album_art_key_for_track(track: &Track, path: &Path) -> String {
    let folder = path
        .parent()
        .map(|parent| parent.to_string_lossy())
        .unwrap_or_default();

    format!("{}\0{}", album_key_for_track(track), folder)
}

fn cover_art_candidate(
    cover_art_dir: Option<&Path>,
    album_art_key: &str,
    track_path: &Path,
    embedded_cover_art: Option<&EmbeddedCoverArt>,
) -> Option<CachedCoverArt> {
    if let Some(path) = embedded_cover_art
        .and_then(|cover_art| save_embedded_album_cover(cover_art_dir, album_art_key, cover_art))
    {
        return Some(CachedCoverArt {
            path,
            priority: CoverArtPriority::Embedded,
        });
    }

    let folder_cover_art = folder_cover_art(track_path)?;
    let priority = folder_cover_art.priority;
    let path = save_folder_album_cover(cover_art_dir, album_art_key, &folder_cover_art)?;

    Some(CachedCoverArt { path, priority })
}

fn save_embedded_album_cover(
    cover_art_dir: Option<&Path>,
    album_art_key: &str,
    cover_art: &EmbeddedCoverArt,
) -> Option<String> {
    let cover_art_dir = cover_art_dir?;
    fs::create_dir_all(cover_art_dir).ok()?;

    let file_name = format!(
        "{:016x}-{:016x}.{}",
        stable_hash(album_art_key),
        stable_hash_bytes(&cover_art.data),
        cover_art.extension
    );
    let cover_art_path = cover_art_dir.join(file_name);
    fs::write(&cover_art_path, &cover_art.data).ok()?;

    Some(cover_art_path.to_string_lossy().into_owned())
}

fn save_folder_album_cover(
    cover_art_dir: Option<&Path>,
    album_art_key: &str,
    cover_art: &FolderCoverArt,
) -> Option<String> {
    let cover_art_dir = cover_art_dir?;
    fs::create_dir_all(cover_art_dir).ok()?;

    let metadata = fs::metadata(&cover_art.path).ok()?;
    let modified_time = metadata
        .modified()
        .ok()
        .and_then(system_time_to_unix)
        .unwrap_or(0);
    let source_key = format!(
        "{}\0{}\0{}\0{}",
        album_art_key,
        cover_art.path.to_string_lossy(),
        metadata.len(),
        modified_time
    );
    let file_name = format!(
        "{:016x}-{:016x}.{}",
        stable_hash(album_art_key),
        stable_hash(&source_key),
        cover_art.extension
    );
    let cover_art_path = cover_art_dir.join(file_name);
    fs::copy(&cover_art.path, &cover_art_path).ok()?;

    Some(cover_art_path.to_string_lossy().into_owned())
}

fn folder_cover_art(track_path: &Path) -> Option<FolderCoverArt> {
    let directory = track_path.parent()?;
    let entries = folder_image_candidates(directory)?;

    for preferred_name in PREFERRED_COVER_NAMES {
        for preferred_extension in COVER_IMAGE_EXTENSIONS {
            if let Some(cover_art) = entries.iter().find_map(|path| {
                let stem_matches = path
                    .file_stem()
                    .and_then(|stem| stem.to_str())
                    .map(|stem| stem.eq_ignore_ascii_case(preferred_name))
                    .unwrap_or(false);
                let extension_matches = path
                    .extension()
                    .and_then(|extension| extension.to_str())
                    .map(|extension| extension.eq_ignore_ascii_case(preferred_extension))
                    .unwrap_or(false);

                if stem_matches && extension_matches {
                    valid_folder_cover_art(path, CoverArtPriority::FolderNamed)
                } else {
                    None
                }
            }) {
                return Some(cover_art);
            }
        }
    }

    entries
        .iter()
        .find_map(|path| valid_folder_cover_art(path, CoverArtPriority::FolderFallback))
}

fn cached_lyrics_file(track: &Track) -> Option<LyricsFile> {
    let path = PathBuf::from(track.lyrics_path.as_ref()?);
    let kind = track.lyrics_kind.as_deref()?;

    if !is_valid_lyrics_file(&path) {
        return None;
    }

    match kind {
        "synced" => Some(LyricsFile {
            path,
            kind: "synced",
            source: "local",
            fetched_at: None,
        }),
        "plain" => Some(LyricsFile {
            path,
            kind: "plain",
            source: "local",
            fetched_at: None,
        }),
        _ => None,
    }
}

fn lyrics_file_for_track(track_path: &Path, track_title: &str) -> Option<LyricsFile> {
    let directory = track_path.parent()?;
    let basename = track_path.file_stem()?.to_string_lossy();
    let candidates = [
        (basename.as_ref(), "lrc", "synced"),
        (basename.as_ref(), "txt", "plain"),
        (track_title, "lrc", "synced"),
        (track_title, "txt", "plain"),
        ("lyrics", "lrc", "synced"),
        ("lyrics", "txt", "plain"),
    ];

    candidates
        .iter()
        .find_map(|(stem, extension, kind)| lyrics_candidate(directory, stem, extension, kind))
}

fn lyrics_candidate(
    directory: &Path,
    expected_stem: &str,
    expected_extension: &str,
    kind: &'static str,
) -> Option<LyricsFile> {
    let entries = fs::read_dir(directory).ok()?;

    for entry in entries.filter_map(Result::ok) {
        let path = entry.path();
        let file_type = entry.file_type().ok()?;

        if !file_type.is_file() {
            continue;
        }

        let stem_matches = path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .map(|stem| stem.eq_ignore_ascii_case(expected_stem))
            .unwrap_or(false);
        let extension_matches = path
            .extension()
            .and_then(|extension| extension.to_str())
            .map(|extension| extension.eq_ignore_ascii_case(expected_extension))
            .unwrap_or(false);

        if stem_matches && extension_matches && is_valid_lyrics_file(&path) {
            return Some(LyricsFile {
                path,
                kind,
                source: "local",
                fetched_at: None,
            });
        }
    }

    None
}

fn is_valid_lyrics_file(path: &Path) -> bool {
    let Some(kind) = lyrics_kind_for_path(path) else {
        return false;
    };
    let Ok(metadata) = fs::metadata(path) else {
        return false;
    };

    matches!(kind, "synced" | "plain")
        && metadata.is_file()
        && metadata.len() > 0
        && metadata.len() <= MAX_LYRICS_BYTES
}

fn lyrics_kind_for_path(path: &Path) -> Option<&'static str> {
    path.extension()
        .and_then(|extension| extension.to_str())
        .and_then(|extension| {
            if extension.eq_ignore_ascii_case("lrc") {
                Some("synced")
            } else if extension.eq_ignore_ascii_case("txt") {
                Some("plain")
            } else {
                None
            }
        })
}

fn read_lyrics_file(lyrics_file: LyricsFile, offset_seconds: f64) -> Option<TrackLyrics> {
    let text = fs::read_to_string(&lyrics_file.path).ok()?;
    let metadata = if lyrics_file.source == "lrclib" {
        lyrics_metadata_path(&lyrics_file.path)
            .and_then(|metadata_path| fs::read_to_string(metadata_path).ok())
            .and_then(|value| serde_json::from_str::<LyricsCacheMetadata>(&value).ok())
    } else {
        None
    };
    let track_path = metadata
        .as_ref()
        .map(|metadata| metadata.track_path.clone());

    Some(TrackLyrics {
        path: lyrics_file.path.to_string_lossy().into_owned(),
        kind: lyrics_file.kind.to_owned(),
        text,
        source: lyrics_file.source.to_owned(),
        fetched_at: lyrics_file.fetched_at,
        track_path,
        selected_track_name: metadata
            .as_ref()
            .and_then(|metadata| metadata.selected_track_name.clone()),
        selected_artist_name: metadata
            .as_ref()
            .and_then(|metadata| metadata.selected_artist_name.clone()),
        selected_album_name: metadata
            .as_ref()
            .and_then(|metadata| metadata.selected_album_name.clone()),
        offset_seconds,
    })
}

fn app_lyrics_file_for_track(app: &AppHandle, track: &Track) -> Option<LyricsFile> {
    let lyrics_dir = app.path().app_data_dir().ok()?.join("lyrics");
    let cache_key = format!("{:016x}", stable_hash(&track.file_path));
    let synced_path = lyrics_dir.join(format!("{cache_key}.lrc"));
    let plain_path = lyrics_dir.join(format!("{cache_key}.txt"));
    let metadata = cached_lyrics_metadata(&lyrics_dir, &cache_key);
    let fetched_at = metadata.as_ref().map(|metadata| metadata.fetched_at);

    if is_valid_lyrics_file(&synced_path) {
        return Some(LyricsFile {
            path: synced_path,
            kind: "synced",
            source: "lrclib",
            fetched_at,
        });
    }

    if is_valid_lyrics_file(&plain_path) {
        return Some(LyricsFile {
            path: plain_path,
            kind: "plain",
            source: "lrclib",
            fetched_at,
        });
    }

    None
}

fn cached_lyrics_metadata(lyrics_dir: &Path, cache_key: &str) -> Option<LyricsCacheMetadata> {
    let metadata_path = lyrics_dir.join(format!("{cache_key}.json"));
    let value = fs::read_to_string(metadata_path).ok()?;

    serde_json::from_str(&value).ok()
}

fn lyrics_metadata_path(lyrics_path: &Path) -> Option<PathBuf> {
    let stem = lyrics_path.file_stem()?.to_string_lossy();
    Some(lyrics_path.with_file_name(format!("{stem}.json")))
}

async fn search_lrclib_lyrics_results(track: &Track) -> Result<Vec<LrclibLyricsResult>, String> {
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(12))
        .user_agent("Cassette/0.1.0-beta.13 local lyrics lookup")
        .build()
        .map_err(|error| format!("Could not prepare lyrics lookup: {error}"))?;
    let query = lrclib_query(track);

    if query.len() < 2 {
        return Ok(Vec::new());
    }

    let url = reqwest::Url::parse_with_params("https://lrclib.net/api/search", &query)
        .map_err(|error| format!("Could not prepare LRCLIB request: {error}"))?;
    let response = client.get(url).send().await.map_err(|_| {
        "Offline/network error: could not reach LRCLIB. Check your connection.".to_owned()
    })?;

    if response.status() == reqwest::StatusCode::NOT_FOUND {
        return Ok(Vec::new());
    }

    if !response.status().is_success() {
        return Err("Offline/network error: LRCLIB search failed. Try again later.".to_owned());
    }

    let mut results = response
        .json::<Vec<LrclibLyrics>>()
        .await
        .map_err(|_| "LRCLIB returned an unreadable search response.".to_owned())?
        .into_iter()
        .filter_map(|lyrics| lrclib_result_for_picker(lyrics, track))
        .collect::<Vec<_>>();

    results.sort_by(|left, right| {
        lrclib_picker_score(right, track).cmp(&lrclib_picker_score(left, track))
    });

    Ok(results)
}

fn lrclib_query(track: &Track) -> Vec<(&'static str, String)> {
    let mut query = Vec::new();

    query.push(("track_name", track.title.clone()));

    if let Some(artist) = track.artist.as_ref().or(track.album_artist.as_ref()) {
        query.push(("artist_name", artist.clone()));
    }

    if let Some(album) = track.album.as_ref() {
        query.push(("album_name", album.clone()));
    }

    if let Some(duration) = track.duration_seconds {
        query.push(("duration", duration.to_string()));
    }

    query
}

fn text_matches(left: Option<&str>, right: &str) -> bool {
    left.map(|left| left.trim().eq_ignore_ascii_case(right.trim()))
        .unwrap_or(false)
}

fn lrclib_result_for_picker(lyrics: LrclibLyrics, track: &Track) -> Option<LrclibLyricsResult> {
    let synced_lyrics = clean_lyrics_text(lyrics.synced_lyrics);
    let plain_lyrics = clean_lyrics_text(lyrics.plain_lyrics);

    if synced_lyrics.is_none() && plain_lyrics.is_none() {
        return None;
    }

    let track_name = lyrics
        .track_name
        .as_deref()
        .and_then(|value| clean_text(Some(value.to_owned())))
        .unwrap_or_else(|| "Unknown title".to_owned());
    let artist_name = lyrics
        .artist_name
        .as_deref()
        .and_then(|value| clean_text(Some(value.to_owned())))
        .unwrap_or_else(|| "Unknown artist".to_owned());
    let title_match = match_label(Some(&track_name), &track.title);
    let artist_match = track
        .artist
        .as_ref()
        .or(track.album_artist.as_ref())
        .map(|artist| match_label(Some(&artist_name), artist))
        .unwrap_or_else(|| "No library artist".to_owned());
    let duration_difference_seconds = lyrics.duration.and_then(|duration| {
        track
            .duration_seconds
            .map(|track_duration| (duration - f64::from(track_duration)).round() as i64)
    });

    Some(LrclibLyricsResult {
        track_name,
        artist_name,
        album_name: lyrics.album_name.and_then(|value| clean_text(Some(value))),
        duration_seconds: lyrics.duration,
        has_synced_lyrics: synced_lyrics.is_some(),
        has_plain_lyrics: plain_lyrics.is_some(),
        synced_lyrics,
        plain_lyrics,
        title_match,
        artist_match,
        duration_difference_seconds,
        source: "LRCLIB".to_owned(),
    })
}

fn clean_lyrics_text(text: Option<String>) -> Option<String> {
    text.map(|text| text.trim().to_owned())
        .filter(|text| !text.is_empty())
}

fn match_label(candidate: Option<&str>, expected: &str) -> String {
    let Some(candidate) = candidate else {
        return "No match data".to_owned();
    };
    let candidate = normalize_lrclib_match_text(candidate);
    let expected = normalize_lrclib_match_text(expected);

    if candidate.is_empty() || expected.is_empty() {
        return "No match data".to_owned();
    }

    if candidate == expected {
        return "Exact match".to_owned();
    }

    if candidate.contains(&expected) || expected.contains(&candidate) {
        return "Close match".to_owned();
    }

    let candidate_words = candidate.split_whitespace().collect::<HashSet<_>>();
    let expected_words = expected.split_whitespace().collect::<HashSet<_>>();
    let shared_words = candidate_words.intersection(&expected_words).count();

    if shared_words > 0 && shared_words * 2 >= expected_words.len().max(1) {
        "Close match".to_owned()
    } else {
        "Different".to_owned()
    }
}

fn normalize_lrclib_match_text(value: &str) -> String {
    value
        .chars()
        .flat_map(|character| character.to_lowercase())
        .map(|character| {
            if character.is_alphanumeric() {
                character
            } else {
                ' '
            }
        })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn lrclib_picker_score(result: &LrclibLyricsResult, track: &Track) -> i64 {
    let mut score = 0;

    if result.has_synced_lyrics {
        score += 10_000;
    }

    score += match result.title_match.as_str() {
        "Exact match" => 1_000,
        "Close match" => 450,
        _ => 0,
    };
    score += match result.artist_match.as_str() {
        "Exact match" => 500,
        "Close match" => 225,
        _ => 0,
    };

    if let Some(album) = track.album.as_ref() {
        if text_matches(result.album_name.as_deref(), album) {
            score += 250;
        }
    }

    if let Some(difference) = result.duration_difference_seconds {
        score += 100_i64.saturating_sub(difference.abs().min(100));
    }

    score
}

fn found_lyrics_from_result(result: &LrclibLyricsResult) -> Option<FoundLyrics> {
    if let Some(text) = result
        .synced_lyrics
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty())
    {
        return Some(FoundLyrics {
            kind: "synced",
            text: text.to_owned(),
        });
    }

    result
        .plain_lyrics
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(|text| FoundLyrics {
            kind: "plain",
            text: text.to_owned(),
        })
}

fn save_app_lyrics(
    app: &AppHandle,
    track: &Track,
    lyrics: FoundLyrics,
    selected_result: Option<&LrclibLyricsResult>,
    replace_cached: bool,
    offset_seconds: f64,
) -> Result<TrackLyrics, String> {
    let lyrics_dir = app
        .path()
        .app_data_dir()
        .map_err(|error| format!("Could not resolve Cassette data folder: {error}"))?
        .join("lyrics");
    fs::create_dir_all(&lyrics_dir)
        .map_err(|error| format!("Could not create lyrics cache folder: {error}"))?;

    let cache_key = format!("{:016x}", stable_hash(&track.file_path));
    let extension = if lyrics.kind == "synced" {
        "lrc"
    } else {
        "txt"
    };
    let path = lyrics_dir.join(format!("{cache_key}.{extension}"));
    let opposite_extension = if lyrics.kind == "synced" {
        "txt"
    } else {
        "lrc"
    };
    let opposite_path = lyrics_dir.join(format!("{cache_key}.{opposite_extension}"));
    let metadata_path = lyrics_dir.join(format!("{cache_key}.json"));

    if path.exists() && !replace_cached {
        return Err("Lyrics are already cached for this track.".to_owned());
    }

    let text = lyrics.text;
    fs::write(&path, &text).map_err(|error| format!("Could not save lyrics cache: {error}"))?;
    if replace_cached && opposite_path.exists() {
        let _ = fs::remove_file(opposite_path);
    }

    let fetched_at = unix_timestamp();
    let metadata = LyricsCacheMetadata {
        track_path: track.file_path.clone(),
        lyrics_kind: lyrics.kind.to_owned(),
        source: "LRCLIB".to_owned(),
        fetched_at,
        selected_track_name: selected_result.map(|result| result.track_name.clone()),
        selected_artist_name: selected_result.map(|result| result.artist_name.clone()),
        selected_album_name: selected_result.and_then(|result| result.album_name.clone()),
    };
    let metadata_json = serde_json::to_string_pretty(&metadata)
        .map_err(|error| format!("Could not prepare lyrics cache metadata: {error}"))?;
    fs::write(&metadata_path, metadata_json)
        .map_err(|error| format!("Could not save lyrics cache metadata: {error}"))?;

    Ok(TrackLyrics {
        path: path.to_string_lossy().into_owned(),
        kind: lyrics.kind.to_owned(),
        text,
        source: "lrclib".to_owned(),
        fetched_at: Some(fetched_at),
        track_path: Some(track.file_path.clone()),
        selected_track_name: selected_result.map(|result| result.track_name.clone()),
        selected_artist_name: selected_result.map(|result| result.artist_name.clone()),
        selected_album_name: selected_result.and_then(|result| result.album_name.clone()),
        offset_seconds,
    })
}

fn folder_image_candidates(directory: &Path) -> Option<Vec<PathBuf>> {
    let entries = fs::read_dir(directory).ok()?;
    let mut paths = entries
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let path = entry.path();
            let file_type = entry.file_type().ok()?;

            if file_type.is_file() && is_supported_cover_image_file(&path) {
                Some(path)
            } else {
                None
            }
        })
        .collect::<Vec<_>>();

    paths.sort();

    Some(paths)
}

fn is_supported_cover_image_file(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .map(|extension| {
            COVER_IMAGE_EXTENSIONS
                .iter()
                .any(|supported| extension.eq_ignore_ascii_case(supported))
        })
        .unwrap_or(false)
}

fn valid_folder_cover_art(path: &Path, priority: CoverArtPriority) -> Option<FolderCoverArt> {
    let metadata = fs::metadata(path).ok()?;

    if !metadata.is_file() || metadata.len() == 0 || metadata.len() > MAX_FOLDER_COVER_BYTES {
        return None;
    }

    let mut file = fs::File::open(path).ok()?;
    let mut header = [0u8; 16];
    let bytes_read = file.read(&mut header).ok()?;
    let extension = folder_image_extension(&header[..bytes_read])?;

    Some(FolderCoverArt {
        path: path.to_path_buf(),
        extension,
        priority,
    })
}

fn folder_image_extension(data: &[u8]) -> Option<&'static str> {
    match image_extension(data)? {
        "jpg" => Some("jpg"),
        "png" => Some("png"),
        "webp" => Some("webp"),
        _ => None,
    }
}

fn stable_hash(value: &str) -> u64 {
    stable_hash_bytes(value.as_bytes())
}

fn stable_hash_bytes(value: &[u8]) -> u64 {
    let mut hash = 0xcbf29ce484222325u64;

    for byte in value {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }

    hash
}

fn unix_timestamp() -> i64 {
    system_time_to_unix(SystemTime::now()).unwrap_or(0)
}

fn unique_timestamp_nanos() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0)
}

fn system_time_to_unix(time: SystemTime) -> Option<i64> {
    time.duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|duration| i64::try_from(duration.as_secs()).ok())
}

fn read_track_metadata(path: &Path) -> TrackMetadata {
    let tagged_file = match read_tagged_file(path) {
        Ok(tagged_file) => tagged_file,
        Err(_) => return TrackMetadata::default(),
    };

    let mut metadata = TrackMetadata {
        duration_seconds: duration_seconds(&tagged_file),
        ..TrackMetadata::default()
    };

    if let Some(tag) = tagged_file
        .primary_tag()
        .or_else(|| tagged_file.first_tag())
    {
        metadata.title = clean_text(tag.title().map(|value| value.into_owned()));
        metadata.artist = clean_text(tag.artist().map(|value| value.into_owned()));
        metadata.album = clean_text(tag.album().map(|value| value.into_owned()));
        metadata.album_artist = album_artist(tag);
        metadata.track_number = tag.track();
        metadata.disc_number = tag.disk();
        metadata.year = tag.date().map(|date| date.year);
    }

    metadata.genres = genres(&tagged_file);
    metadata.embedded_cover_art = embedded_cover_art(&tagged_file);

    metadata
}

fn duration_seconds(tagged_file: &lofty::file::TaggedFile) -> Option<u32> {
    let seconds = tagged_file.properties().duration().as_secs();
    u32::try_from(seconds).ok().filter(|seconds| *seconds > 0)
}

fn album_artist(tag: &Tag) -> Option<String> {
    clean_text(
        tag.get_string(ItemKey::AlbumArtist)
            .or_else(|| tag.get_string(ItemKey::AlbumArtists))
            .map(str::to_owned),
    )
}

fn genres(tagged_file: &lofty::file::TaggedFile) -> Vec<String> {
    let genres = tagged_file
        .primary_tag()
        .into_iter()
        .chain(tagged_file.tags().iter())
        .flat_map(|tag| tag.get_strings(ItemKey::Genre))
        .flat_map(split_genres)
        .collect::<Vec<_>>();

    normalize_genres(genres)
}

fn split_genres(value: &str) -> Vec<String> {
    value
        .split([';', ',', '\0'])
        .filter_map(|genre| clean_text(Some(genre.to_owned())))
        .collect()
}

fn normalize_genres(genres: Vec<String>) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut normalized = Vec::new();

    for genre in genres {
        let key = genre.to_lowercase();

        if seen.insert(key) {
            normalized.push(genre);
        }
    }

    if normalized.is_empty() {
        normalized.push("Unknown Genre".to_owned());
    }

    normalized
}

fn embedded_cover_art(tagged_file: &lofty::file::TaggedFile) -> Option<EmbeddedCoverArt> {
    tagged_file
        .primary_tag()
        .into_iter()
        .chain(tagged_file.tags().iter())
        .flat_map(Tag::pictures)
        .find_map(cover_art_from_picture)
}

fn cover_art_from_picture(picture: &Picture) -> Option<EmbeddedCoverArt> {
    let data = picture.data();
    let extension = image_extension(data)?;

    Some(EmbeddedCoverArt {
        extension,
        data: data.to_vec(),
    })
}

fn image_extension(data: &[u8]) -> Option<&'static str> {
    if data.starts_with(&[0xff, 0xd8, 0xff]) {
        return Some("jpg");
    }

    if data.starts_with(&[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a]) {
        return Some("png");
    }

    if data.len() >= 12 && data.starts_with(b"RIFF") && &data[8..12] == b"WEBP" {
        return Some("webp");
    }

    if data.starts_with(b"GIF87a") || data.starts_with(b"GIF89a") {
        return Some("gif");
    }

    if data.starts_with(b"BM") {
        return Some("bmp");
    }

    if data.starts_with(&[b'I', b'I', 0x2a, 0x00]) || data.starts_with(&[b'M', b'M', 0x00, 0x2a]) {
        return Some("tif");
    }

    None
}

fn clean_text(value: Option<String>) -> Option<String> {
    value
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

fn validate_play_event_id(event_id: &str) -> Result<(), String> {
    if !(8..=128).contains(&event_id.len())
        || !event_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b':'))
    {
        return Err("Playback event identifier is invalid.".to_owned());
    }

    Ok(())
}

fn title_from_path(path: &Path) -> String {
    path.file_stem()
        .and_then(|stem| stem.to_str())
        .map(|stem| stem.replace(['_', '-'], " "))
        .filter(|title| !title.trim().is_empty())
        .unwrap_or_else(|| "Unknown Track".into())
}

fn video_title_from_path(path: &Path) -> String {
    path.file_stem()
        .and_then(|stem| stem.to_str())
        .map(|stem| stem.replace(['_', '-'], " "))
        .filter(|title| !title.trim().is_empty())
        .unwrap_or_else(|| "Untitled Video".into())
}

#[cfg(test)]
mod play_history_tests {
    use super::*;

    struct TestLibrary {
        directory: PathBuf,
        database_path: PathBuf,
    }

    impl TestLibrary {
        fn new(label: &str) -> Self {
            let directory = std::env::temp_dir().join(format!(
                "cassette-play-history-{label}-{}-{}",
                std::process::id(),
                unique_timestamp_nanos()
            ));
            fs::create_dir(&directory).expect("create play-history test directory");
            let database_path = directory.join("library.sqlite3");
            Self {
                directory,
                database_path,
            }
        }

        fn open(&self) -> LibraryDatabase {
            LibraryDatabase::open(self.database_path.clone()).expect("open test library")
        }
    }

    impl Drop for TestLibrary {
        fn drop(&mut self) {
            if !std::thread::panicking() {
                fs::remove_dir_all(&self.directory).expect("remove play-history test directory");
            }
        }
    }

    fn test_track(path: &str) -> Track {
        Track {
            id: path.to_owned(),
            file_path: path.to_owned(),
            file_name: Path::new(path)
                .file_name()
                .expect("test filename")
                .to_string_lossy()
                .into_owned(),
            extension: "flac".to_owned(),
            title: "Test track".to_owned(),
            artist: Some("Test artist".to_owned()),
            album: Some("Test album".to_owned()),
            album_artist: None,
            genres: vec!["Test".to_owned()],
            track_number: Some(1),
            disc_number: Some(1),
            year: Some(2026),
            duration_seconds: Some(60),
            modified_time: Some(1_700_000_000),
            file_size: Some(1024),
            scanned_at: Some(1_700_000_000),
            cover_art_path: None,
            lyrics_path: None,
            lyrics_kind: None,
            is_favorite: false,
            play_count: 0,
            last_played_at: None,
        }
    }

    fn seed_tracks(database: &mut LibraryDatabase, tracks: &mut [Track]) {
        database
            .replace_library(Path::new("/synthetic-music"), tracks, 1_700_000_000)
            .expect("seed tracks");
    }

    #[test]
    fn custom_cover_survives_rescan_and_restores_original_art() {
        let fixture = TestLibrary::new("custom-cover");
        let mut database = fixture.open();
        let mut track = test_track("/synthetic-music/test.flac");
        track.cover_art_path = Some("original.png".into());
        seed_tracks(&mut database, std::slice::from_mut(&mut track));
        let album_id = album_key_for_track(&track);
        let directory = fixture.directory.join("cover-art");
        let source = fixture.directory.join("cover");
        image::RgbImage::from_pixel(2, 2, image::Rgb([16, 32, 64]))
            .save_with_format(&source, image::ImageFormat::Png)
            .unwrap();
        let custom = database
            .set_album_cover(
                &album_id,
                &directory,
                Some(read_custom_cover(&source).unwrap()),
            )
            .unwrap()
            .remove(&album_id)
            .unwrap();
        assert_eq!(fs::read(&custom).unwrap(), fs::read(&source).unwrap());
        fs::write(&source, b"not an image").unwrap();
        assert!(read_custom_cover(&source).is_err());
        seed_tracks(&mut database, std::slice::from_mut(&mut track));
        drop(database);
        let mut database = fixture.open();
        assert_eq!(
            database.load_cache().unwrap().album_covers[&album_id],
            custom
        );
        assert!(database
            .set_album_cover(&album_id, &directory, None)
            .unwrap()
            .is_empty());
        assert!(!Path::new(&custom).exists());
        assert_eq!(
            database.load_cache().unwrap().tracks[0]
                .cover_art_path
                .as_deref(),
            Some("original.png")
        );
    }

    #[test]
    fn favorites_survive_an_omitted_track_and_restart() {
        let library = TestLibrary::new("favorites");
        let mut database = library.open();
        let track = test_track("/synthetic-music/one.flac");
        seed_tracks(&mut database, &mut [track.clone()]);
        assert!(database.toggle_favorite(&track.id).unwrap());
        seed_tracks(&mut database, &mut []);
        drop(database);

        let mut database = library.open();
        let mut restored = [track.clone()];
        seed_tracks(&mut database, &mut restored);
        assert!(restored[0].is_favorite);
        assert!(!database.toggle_favorite(&track.id).unwrap());
        seed_tracks(&mut database, &mut []);
        let mut restored = [track];
        seed_tracks(&mut database, &mut restored);
        assert!(!restored[0].is_favorite);
    }

    #[test]
    fn imported_folder_persists_without_replacing_the_primary_library() {
        let library = TestLibrary::new("import-folder");
        let main = library.directory.join("main");
        let extra = library.directory.join("ripped");
        fs::create_dir(&main).unwrap();
        fs::create_dir(&extra).unwrap();
        fs::write(main.join("main.flac"), b"scan fixture").unwrap();
        fs::write(extra.join("rip.flac"), b"scan fixture").unwrap();
        let mut database = library.open();
        let mut tracks = scan_audio_directory_root(&main, 10, None).unwrap();
        database.replace_library(&main, &mut tracks, 10).unwrap();

        let (primary, extras, added) = database.plan_scan(&extra, true).unwrap();
        assert_eq!(primary, main);
        assert_eq!(extras, [extra.clone()]);
        let mut tracks =
            scan_audio_directory_roots([main.as_path(), extra.as_path()], 20, None).unwrap();
        database
            .replace_library_with_import(
                &primary,
                &mut tracks,
                20,
                added.as_deref(),
                &HashMap::new(),
                None,
            )
            .unwrap();
        assert_eq!(database.load_cache().unwrap().tracks.len(), 2);
        drop(database);

        let database = library.open();
        assert_eq!(
            database.active_library_roots().unwrap(),
            [main.clone(), extra.clone()]
        );
        assert_eq!(database.plan_scan(&main, false).unwrap().1, [extra.clone()]);
        assert!(database.plan_scan(&extra, true).unwrap().2.is_none());
        let missing = library.directory.join("missing");
        assert!(scan_audio_directory_roots([main.as_path(), missing.as_path()], 30, None).is_err());
        assert_eq!(database.load_cache().unwrap().tracks.len(), 2);
    }

    #[test]
    fn playlist_moves_between_playable_tracks_across_missing_entries() {
        let library = TestLibrary::new("playlist-move");
        let mut database = library.open();
        let mut tracks = [
            test_track("/synthetic-music/first.flac"),
            test_track("/synthetic-music/missing.flac"),
            test_track("/synthetic-music/second.flac"),
        ];
        seed_tracks(&mut database, &mut tracks);
        let playlist = database.create_playlist("Test playlist").unwrap();
        for track in &tracks {
            database
                .add_track_to_playlist(&playlist.id, &track.id)
                .unwrap();
        }
        seed_tracks(&mut database, &mut [tracks[0].clone(), tracks[2].clone()]);
        let updated = database
            .move_playlist_track(&playlist.id, &tracks[2].id, "up")
            .unwrap();
        assert_eq!(
            updated.track_ids,
            [
                tracks[2].id.clone(),
                tracks[1].id.clone(),
                tracks[0].id.clone()
            ]
        );
    }

    #[test]
    fn selected_tracks_append_in_order_and_failed_creation_rolls_back() {
        let fixture = TestLibrary::new("playlist-bulk");
        let mut database = fixture.open();
        let mut tracks = [
            test_track("/synthetic-music/one.flac"),
            test_track("/synthetic-music/two.flac"),
            test_track("/synthetic-music/three.flac"),
        ];
        seed_tracks(&mut database, &mut tracks);
        let ids = tracks
            .iter()
            .map(|track| track.id.clone())
            .collect::<Vec<_>>();
        let playlist = database
            .add_selected_tracks_to_playlist(None, Some("Selection"), &ids[..1])
            .unwrap();
        let same = database
            .add_selected_tracks_to_playlist(Some(&playlist.id), None, &ids)
            .unwrap();
        assert_eq!(same.track_ids, ids);
        assert!(database
            .add_selected_tracks_to_playlist(
                None,
                Some("Rollback"),
                &[ids[0].clone(), "missing".into()],
            )
            .is_err());
        assert!(!database.playlist_name_exists("Rollback").unwrap());
    }

    #[test]
    fn corrupted_library_opens_a_separate_cache_and_preserves_original_bytes() {
        let fixture = TestLibrary::new("corrupt-startup");
        let invalid = b"This is not a SQLite database";
        fs::write(&fixture.database_path, invalid).unwrap();
        let mut recovered =
            LibraryDatabase::open_startup(Ok(fixture.database_path.clone())).unwrap();
        let cache = recovered.load_cache().unwrap();
        assert!(cache
            .recovery_notice
            .unwrap()
            .contains("separate recovery library"));
        assert!(cache.tracks.is_empty());
        assert_eq!(fs::read(&fixture.database_path).unwrap(), invalid);

        seed_tracks(
            &mut recovered,
            &mut [test_track("/synthetic-music/recovered.flac")],
        );
        drop(recovered);
        let reopened = LibraryDatabase::open_startup(Ok(fixture.database_path.clone())).unwrap();
        assert_eq!(reopened.load_cache().unwrap().tracks.len(), 1);
        assert_eq!(fs::read(&fixture.database_path).unwrap(), invalid);
        drop(reopened);

        fs::remove_file(&fixture.database_path).unwrap();
        let reopened = LibraryDatabase::open_startup(Ok(fixture.database_path.clone())).unwrap();
        assert_eq!(reopened.load_cache().unwrap().tracks.len(), 1);
        assert!(!fixture.database_path.exists());
    }

    #[test]
    fn missing_data_folder_uses_a_temporary_library_with_notice() {
        let database =
            LibraryDatabase::open_startup(Err("Data folder is unavailable".into())).unwrap();
        let notice = database.load_cache().unwrap().recovery_notice.unwrap();
        assert!(notice.contains("temporary library"));
    }

    #[test]
    fn tag_replacement_keeps_long_original_name_until_ready_and_scan_ignores_copies() {
        let fixture = TestLibrary::new("tag-crash-window");
        let original = fixture.directory.join(format!("{}.flac", "A".repeat(233)));
        let staged = unique_sidecar_path(&original, "tmp").unwrap();
        let backup = unique_sidecar_path(&original, "backup").unwrap();
        fs::write(&original, b"original audio fixture").unwrap();
        fs::write(&staged, b"edited audio fixture").unwrap();
        retain_tag_backup(&original, &backup).unwrap();

        assert_eq!(fs::read(&original).unwrap(), b"original audio fixture");
        assert_eq!(fs::read(&backup).unwrap(), b"original audio fixture");
        let tracks = scan_audio_directory_root(&fixture.directory, 1, None).unwrap();
        assert_eq!(tracks.len(), 1);
        assert_eq!(Path::new(&tracks[0].file_path), original);

        fs::rename(&staged, &original).unwrap();
        assert_eq!(fs::read(&original).unwrap(), b"edited audio fixture");
        assert_eq!(fs::read(&backup).unwrap(), b"original audio fixture");
    }

    #[test]
    fn scanner_reports_legacy_orphan_backup_without_indexing_it() {
        let fixture = TestLibrary::new("legacy-tag-recovery");
        let backup = fixture
            .directory
            .join(".Song.flac.cassette-1234-0.backup.flac");
        fs::write(&backup, b"retained original").unwrap();
        let error = scan_audio_directory_root(&fixture.directory, 1, None).unwrap_err();
        assert!(error.contains("Restore it as"));
        assert_eq!(fs::read(backup).unwrap(), b"retained original");
    }

    #[cfg(any(target_os = "linux", target_os = "windows"))]
    #[test]
    fn rip_rejects_a_different_disc_before_writing_tracks() {
        assert!(verify_cd_identity(Some("first"), Some("second")).is_err());
        assert!(verify_cd_identity(Some("first"), None).is_err());
        assert!(verify_cd_identity(Some("first"), Some("first")).is_ok());
    }

    fn event_count(database: &LibraryDatabase) -> i64 {
        database
            .connection
            .query_row("SELECT COUNT(*) FROM track_play_events", [], |row| {
                row.get(0)
            })
            .expect("count play events")
    }

    #[test]
    fn repeated_callback_event_is_idempotent_and_atomic() {
        let library = TestLibrary::new("duplicate");
        let mut database = library.open();
        let mut tracks = vec![test_track("/synthetic-music/one.flac")];
        seed_tracks(&mut database, &mut tracks);

        let first = database
            .record_play(&tracks[0].id, "play-event-0001")
            .expect("record first callback");
        let repeated = database
            .record_play(&tracks[0].id, "play-event-0001")
            .expect("repeat same callback");

        assert_eq!(first.play_count, 1);
        assert_eq!(repeated.play_count, 1);
        assert_eq!(event_count(&database), 1);

        let missing_error = database
            .record_play("/synthetic-music/missing.flac", "play-event-0002")
            .expect_err("missing track must roll back event");
        assert!(missing_error.contains("not in the library cache"));
        assert_eq!(event_count(&database), 1);
    }

    #[test]
    fn qualifying_play_time_survives_delayed_and_reordered_database_writes() {
        let library = TestLibrary::new("received-time");
        let mut database = library.open();
        let mut tracks = vec![test_track("/synthetic-music/dated.flac")];
        seed_tracks(&mut database, &mut tracks);
        database
            .record_play_at(&tracks[0].id, "newer-received-play", 200)
            .unwrap();
        let delayed = database
            .record_play_at(&tracks[0].id, "older-delayed-play", 100)
            .unwrap();
        assert_eq!(delayed.play_count, 2);
        assert_eq!(delayed.last_played_at, Some(200));
        let (played, recorded): (i64, i64) = database.connection.query_row(
            "SELECT played_at_utc, recorded_at_utc FROM track_play_events WHERE event_id = 'older-delayed-play'",
            [], |row| Ok((row.get(0)?, row.get(1)?)),
        ).unwrap();
        assert_eq!(played, 100);
        assert!(recorded > played);
        database
            .record_play_at(&tracks[0].id, "older-delayed-play", 999)
            .unwrap();
        assert_eq!(event_count(&database), 2);
        assert_eq!(
            database
                .track_by_id(&tracks[0].id)
                .unwrap()
                .unwrap()
                .last_played_at,
            Some(200)
        );
    }

    #[test]
    fn events_survive_restart_rescan_and_tag_metadata_refresh() {
        let library = TestLibrary::new("persistence");
        let track_id = "/synthetic-music/persistent.flac";
        {
            let mut database = library.open();
            let mut tracks = vec![test_track(track_id)];
            seed_tracks(&mut database, &mut tracks);
            database
                .record_play(track_id, "play-event-persist")
                .expect("record persistent event");
        }

        let mut database = library.open();
        assert_eq!(event_count(&database), 1);
        let mut rescanned = vec![test_track(track_id)];
        rescanned[0].title = "Rescanned title".to_owned();
        database
            .replace_library(Path::new("/synthetic-music"), &mut rescanned, 1_700_000_100)
            .expect("rescan library");
        assert_eq!(rescanned[0].play_count, 1);
        assert_eq!(event_count(&database), 1);

        let mut retagged = test_track(track_id);
        retagged.title = "Tag-edited title".to_owned();
        database
            .update_cached_track(&mut retagged)
            .expect("refresh tag-edited track");
        assert_eq!(retagged.play_count, 1);
        assert_eq!(event_count(&database), 1);
    }

    #[test]
    fn migration_preserves_totals_and_only_the_known_legacy_timestamp() {
        let library = TestLibrary::new("migration");
        let track_id = "/synthetic-music/legacy.flac";
        {
            let mut database = library.open();
            let mut tracks = vec![
                test_track(track_id),
                test_track("/synthetic-music/undated-legacy.flac"),
            ];
            seed_tracks(&mut database, &mut tracks);
            database
                .connection
                .execute(
                    "UPDATE tracks SET play_count = 7, last_played_at = 1_700_123_456 WHERE id = ?1",
                    [track_id],
                )
                .expect("create legacy total");
            database
                .connection
                .execute(
                    "UPDATE tracks SET play_count = 3, last_played_at = NULL WHERE id = ?1",
                    ["/synthetic-music/undated-legacy.flac"],
                )
                .expect("create undated legacy total");
            database
                .connection
                .execute_batch(
                    "
                    DROP TABLE track_play_events;
                    DELETE FROM library_meta WHERE key = 'detailed_play_history_started_at_utc';
                    ",
                )
                .expect("restore pre-ledger schema");
        }

        let database = library.open();
        let total: i64 = database
            .connection
            .query_row(
                "SELECT play_count FROM tracks WHERE id = ?1",
                [track_id],
                |row| row.get(0),
            )
            .expect("read preserved total");
        let legacy_event: (String, i64) = database
            .connection
            .query_row(
                "SELECT source, played_at_utc FROM track_play_events WHERE track_id = ?1",
                [track_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("read migrated timestamp");
        let undated_total: i64 = database
            .connection
            .query_row(
                "SELECT play_count FROM tracks WHERE id = ?1",
                ["/synthetic-music/undated-legacy.flac"],
                |row| row.get(0),
            )
            .expect("read undated legacy total");

        assert_eq!(total, 7);
        assert_eq!(undated_total, 3);
        assert_eq!(event_count(&database), 1);
        assert_eq!(
            legacy_event,
            ("legacy_last_played".to_owned(), 1_700_123_456)
        );
        assert!(database
            .meta_value("detailed_play_history_started_at_utc")
            .expect("read tracking start")
            .is_some());
    }

    #[test]
    fn date_ranges_are_start_inclusive_and_end_exclusive() {
        let library = TestLibrary::new("date-range");
        let database = library.open();
        for (event_id, track_id, timestamp) in [
            ("range-event-0099", "track-a", 99),
            ("range-event-0100", "track-a", 100),
            ("range-event-0199", "track-a", 199),
            ("range-event-0200", "track-a", 200),
            ("range-event-other", "track-b", 150),
        ] {
            database
                .connection
                .execute(
                    "
                    INSERT INTO track_play_events (
                        event_id, track_id, played_at_utc, recorded_at_utc, source
                    ) VALUES (?1, ?2, ?3, ?3, 'qualified_play')
                    ",
                    params![event_id, track_id, timestamp],
                )
                .expect("insert boundary event");
        }

        let track_count: i64 = database
            .connection
            .query_row(
                "
                SELECT COUNT(*)
                FROM track_play_events
                WHERE track_id = ?1 AND played_at_utc >= ?2 AND played_at_utc < ?3
                ",
                params!["track-a", 100, 200],
                |row| row.get(0),
            )
            .expect("query track date range");
        let all_count: i64 = database
            .connection
            .query_row(
                "
                SELECT COUNT(*)
                FROM track_play_events
                WHERE played_at_utc >= ?1 AND played_at_utc < ?2
                ",
                params![100, 200],
                |row| row.get(0),
            )
            .expect("query overall date range");
        let indexes = database
            .connection
            .prepare(
                "SELECT name FROM sqlite_master WHERE type = 'index' AND tbl_name = 'track_play_events'",
            )
            .expect("prepare index query")
            .query_map([], |row| row.get::<_, String>(0))
            .expect("query play-history indexes")
            .collect::<rusqlite::Result<HashSet<_>>>()
            .expect("collect play-history indexes");

        assert_eq!(track_count, 2);
        assert_eq!(all_count, 3);
        assert!(indexes.contains("idx_track_play_events_played_at_utc"));
        assert!(indexes.contains("idx_track_play_events_track_played_at_utc"));
    }
}

#[cfg(test)]
mod tag_editor_tests {
    use super::*;
    use lofty::id3::v2::{BinaryFrame, Frame, FrameId};
    use lofty::mp4::{Atom, AtomData, AtomIdent};
    use lofty::ogg::OggPictureStorage;
    use lofty::picture::PictureInformation;
    use std::borrow::Cow;
    use std::sync::{mpsc, Arc};
    use std::thread;

    const REAL_FLAC_ENV: &str = "CASSETTE_TAG_TEST_FLAC";
    const TEST_PNG: &[u8] = &[
        0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, b'I', b'H', b'D',
        b'R', 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1f,
        0x15, 0xc4, 0x89, 0x00, 0x00, 0x00, 0x0d, b'I', b'D', b'A', b'T', 0x08, 0xd7, 0x63, 0xf8,
        0xcf, 0xc0, 0xf0, 0x1f, 0x00, 0x05, 0x00, 0x01, 0xff, 0x89, 0x99, 0x3d, 0x1d, 0x00, 0x00,
        0x00, 0x00, b'I', b'E', b'N', b'D', 0xae, 0x42, 0x60, 0x82,
    ];

    struct TestAudioFile {
        directory: PathBuf,
        path: PathBuf,
    }

    impl TestAudioFile {
        fn new(label: &str) -> Self {
            let source = std::env::var_os(REAL_FLAC_ENV).unwrap_or_else(|| {
                panic!("{REAL_FLAC_ENV} must point to the disposable copied FLAC")
            });
            let source = PathBuf::from(source);
            assert!(
                source.is_file(),
                "test FLAC does not exist: {}",
                source.display()
            );
            assert_eq!(
                source.extension().and_then(|value| value.to_str()),
                Some("flac"),
                "test input must be a disposable FLAC copy"
            );

            let safe_label =
                label.replace(|character: char| !character.is_ascii_alphanumeric(), "_");
            let directory = std::env::temp_dir().join(format!(
                "Cassette Tag Editor Rust Test-{}-{}-{safe_label}",
                std::process::id(),
                unique_timestamp_nanos(),
            ));
            fs::create_dir(&directory).expect("create isolated test directory");
            let path = directory.join("copied-track.flac");
            fs::copy(&source, &path).expect("copy disposable FLAC into isolated test directory");

            Self { directory, path }
        }

        fn sidecars(&self) -> Vec<PathBuf> {
            let mut sidecars = fs::read_dir(&self.directory)
                .expect("read test directory")
                .filter_map(Result::ok)
                .map(|entry| entry.path())
                .filter(|path| {
                    path.file_name()
                        .and_then(|name| name.to_str())
                        .is_some_and(|name| name.contains(".cassette-"))
                })
                .collect::<Vec<_>>();
            sidecars.sort();
            sidecars
        }
    }

    impl Drop for TestAudioFile {
        fn drop(&mut self) {
            if !thread::panicking() {
                fs::remove_dir_all(&self.directory).expect("clean isolated test directory");
            } else {
                eprintln!(
                    "preserving failed tag-editor test artifacts at {}",
                    self.directory.display()
                );
            }
        }
    }

    #[derive(Debug, PartialEq, Eq)]
    struct UnrelatedMetadataSnapshot {
        items: Vec<String>,
        raw_vorbis_items: Vec<(String, String)>,
        pictures: Vec<(String, Picture)>,
    }

    fn request_for(path: &Path) -> UpdateTrackTagsRequest {
        let tagged_file = read_tagged_file(path).expect("read test FLAC tags");
        let values = track_tag_values_from_file(&tagged_file);

        UpdateTrackTagsRequest {
            track_id: path.to_string_lossy().into_owned(),
            title: values.title,
            artist: values.artist,
            album: values.album,
            album_artist: values.album_artist,
            genre: values.genre,
            year: values.year,
            track_number: values.track_number,
            disc_number: values.disc_number,
        }
    }

    fn values_for(path: &Path) -> TrackTagValues {
        track_tag_values_from_file(&read_tagged_file(path).expect("reopen test FLAC"))
    }

    fn unrelated_metadata(path: &Path) -> UnrelatedMetadataSnapshot {
        let tagged_file = read_tagged_file(path).expect("read complete metadata snapshot");
        let mut items = Vec::new();
        let mut raw_vorbis_items = raw_vorbis_items(path)
            .into_iter()
            .filter(|(key, _)| !is_editable_vorbis_key(key))
            .collect::<Vec<_>>();
        let mut pictures = Vec::new();

        for tag in tagged_file.tags() {
            let tag_type = format!("{:?}", tag.tag_type());
            for item in tag.items() {
                if !is_editable_item_key(item.key()) {
                    items.push(format!(
                        "{tag_type}|{:?}|{}|{:?}",
                        item.key(),
                        item.description(),
                        item.value(),
                    ));
                }
            }
            pictures.extend(
                tag.pictures()
                    .iter()
                    .cloned()
                    .map(|picture| (tag_type.clone(), picture)),
            );
        }

        items.sort();
        raw_vorbis_items.sort();
        pictures.sort_by(|left, right| format!("{:?}", left).cmp(&format!("{:?}", right)));
        UnrelatedMetadataSnapshot {
            items,
            raw_vorbis_items,
            pictures,
        }
    }

    fn raw_vorbis_items(path: &Path) -> Vec<(String, String)> {
        let mut input = fs::File::open(path).expect("open FLAC for raw Vorbis snapshot");
        let flac = FlacFile::read_from(&mut input, ParseOptions::new())
            .expect("read format-specific FLAC metadata");
        flac.vorbis_comments()
            .map(|tag| {
                tag.items()
                    .map(|(key, value)| (key.to_owned(), value.to_owned()))
                    .collect()
            })
            .unwrap_or_default()
    }

    fn is_editable_vorbis_key(key: &str) -> bool {
        matches!(
            key.to_ascii_uppercase().as_str(),
            "TITLE"
                | "ARTIST"
                | "ALBUM"
                | "ALBUMARTIST"
                | "ALBUMARTISTS"
                | "GENRE"
                | "DATE"
                | "YEAR"
                | "TRACKNUMBER"
                | "TRACKNUM"
                | "DISCNUMBER"
        )
    }

    fn is_editable_item_key(key: ItemKey) -> bool {
        matches!(
            key,
            ItemKey::TrackTitle
                | ItemKey::TrackArtist
                | ItemKey::AlbumTitle
                | ItemKey::AlbumArtist
                | ItemKey::AlbumArtists
                | ItemKey::Genre
                | ItemKey::RecordingDate
                | ItemKey::Year
                | ItemKey::TrackNumber
                | ItemKey::DiscNumber
        )
    }

    fn add_preservation_metadata(path: &Path) {
        let mut input = fs::File::open(path).expect("read FLAC to add preservation tags");
        let mut flac = FlacFile::read_from(&mut input, ParseOptions::new())
            .expect("read format-specific FLAC metadata");
        drop(input);
        let tag = flac.vorbis_comments_mut().expect("FLAC Vorbis comments");
        tag.insert(
            "COMMENT".to_owned(),
            "Cassette preservation comment".to_owned(),
        );
        tag.insert(
            "LYRICS".to_owned(),
            "Preserve these lyrics exactly".to_owned(),
        );
        tag.insert("REPLAYGAIN_TRACK_GAIN".to_owned(), "-7.25 dB".to_owned());
        tag.insert("REPLAYGAIN_TRACK_PEAK".to_owned(), "0.987654".to_owned());
        tag.insert(
            "MUSICBRAINZ_TRACKID".to_owned(),
            "00000000-1111-2222-3333-444444444444".to_owned(),
        );
        tag.insert(
            "MUSICBRAINZ_ALBUMID".to_owned(),
            "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee".to_owned(),
        );
        tag.insert(
            "CASSETTE_CUSTOM_FIELD".to_owned(),
            "preserve this unknown Vorbis field".to_owned(),
        );
        tag.insert_picture(
            Picture::unchecked(TEST_PNG.to_vec())
                .pic_type(PictureType::CoverFront)
                .mime_type(MimeType::Png)
                .description("Cassette preservation artwork")
                .build(),
            Some(PictureInformation::default()),
        )
        .expect("insert test picture");
        flac.save_to_path(path, WriteOptions::default())
            .expect("save preservation metadata");

        let reopened = read_tagged_file(path).expect("reopen preservation metadata");
        let tag = reopened.primary_tag().expect("reopened FLAC tag");
        assert_eq!(
            tag.get_string(ItemKey::Lyrics),
            Some("Preserve these lyrics exactly")
        );
        assert_eq!(
            tag.get_string(ItemKey::ReplayGainTrackGain),
            Some("-7.25 dB")
        );
        assert_eq!(
            tag.get_string(ItemKey::MusicBrainzRecordingId),
            Some("00000000-1111-2222-3333-444444444444")
        );
        assert!(raw_vorbis_items(path).contains(&(
            "CASSETTE_CUSTOM_FIELD".to_owned(),
            "preserve this unknown Vorbis field".to_owned(),
        )));
        assert_eq!(tag.pictures().len(), 1);
    }

    fn assert_no_sidecars(test_file: &TestAudioFile) {
        assert_eq!(test_file.sidecars(), Vec::<PathBuf>::new());
    }

    fn assert_decodable(path: &Path) {
        let status = Command::new("flac")
            .args(["--silent", "--test"])
            .arg(path)
            .status()
            .expect("run installed flac decoder");
        assert!(status.success(), "flac -t rejected {}", path.display());
    }

    #[test]
    fn invalid_audio_is_rejected_without_writing_regardless_of_extension() {
        let directory = std::env::temp_dir().join(format!(
            "Cassette Tag Format Gate Test-{}-{}",
            std::process::id(),
            unique_timestamp_nanos(),
        ));
        fs::create_dir(&directory).expect("create format-gate test directory");
        let request = UpdateTrackTagsRequest {
            track_id: "format-gate-test".to_owned(),
            title: Some("must not be written".to_owned()),
            artist: None,
            album: None,
            album_artist: None,
            genre: None,
            year: None,
            track_number: None,
            disc_number: None,
        };

        for extension in ["flac", "mp3", "ogg", "opus", "wav", "m4a"] {
            let path = directory.join(format!("track.{extension}"));
            let original = format!("not parsed or modified: {extension}").into_bytes();
            fs::write(&path, &original).expect("create format-gate sentinel file");
            assert!(update_track_tags_file(&path, &request).is_err());
            assert_eq!(fs::read(&path).expect("read rejected sentinel"), original);
        }

        assert!(fs::read_dir(&directory)
            .expect("read format-gate directory")
            .filter_map(Result::ok)
            .all(|entry| !entry.file_name().to_string_lossy().contains(".cassette-")));
        fs::remove_dir_all(directory).expect("clean format-gate test directory");
    }

    #[test]
    #[ignore = "requires CASSETTE_TAG_TEST_FLAC pointing to a disposable real FLAC copy"]
    fn real_copied_flac_baseline_is_readable_and_reported() {
        let test_file = TestAudioFile::new("baseline");
        let tagged_file = read_tagged_file(&test_file.path).expect("read copied real FLAC");
        let values = track_tag_values_from_file(&tagged_file);
        let metadata = unrelated_metadata(&test_file.path);

        eprintln!("copied FLAC: {}", test_file.path.display());
        eprintln!("editable values: {values:#?}");
        eprintln!("all Lofty-visible unrelated items: {:#?}", metadata.items);
        eprintln!("picture count: {}", metadata.pictures.len());
        assert!(tagged_file.properties().duration() > Duration::ZERO);
        assert_decodable(&test_file.path);
    }

    #[test]
    #[ignore = "requires CASSETTE_TAG_TEST_FLAC pointing to a disposable real FLAC copy"]
    fn single_field_update_preserves_every_unrelated_lofty_item() {
        let test_file = TestAudioFile::new("single_field");
        let original_values = values_for(&test_file.path);
        let original_unrelated = unrelated_metadata(&test_file.path);
        let mut request = request_for(&test_file.path);
        request.title = Some("Cassette automated title".to_owned());

        update_track_tags_file(&test_file.path, &request).expect("single-field safe update");

        let actual = values_for(&test_file.path);
        assert_eq!(actual.title.as_deref(), Some("Cassette automated title"));
        assert_eq!(actual.artist, original_values.artist);
        assert_eq!(actual.album, original_values.album);
        assert_eq!(actual.album_artist, original_values.album_artist);
        assert_eq!(actual.genre, original_values.genre);
        assert_eq!(actual.year, original_values.year);
        assert_eq!(actual.track_number, original_values.track_number);
        assert_eq!(actual.disc_number, original_values.disc_number);
        assert_eq!(unrelated_metadata(&test_file.path), original_unrelated);
        assert_decodable(&test_file.path);
        assert_no_sidecars(&test_file);
    }

    #[test]
    #[ignore = "requires CASSETTE_TAG_TEST_FLAC pointing to a disposable real FLAC copy"]
    fn full_supported_field_update_round_trips() {
        let test_file = TestAudioFile::new("all_fields");
        let request = UpdateTrackTagsRequest {
            track_id: test_file.path.to_string_lossy().into_owned(),
            title: Some("Full field title".to_owned()),
            artist: Some("Full field artist".to_owned()),
            album: Some("Full field album".to_owned()),
            album_artist: Some("Full field album artist".to_owned()),
            genre: Some("Electronic; Test Genre".to_owned()),
            year: Some(2031),
            track_number: Some(17),
            disc_number: Some(3),
        };

        update_track_tags_file(&test_file.path, &request).expect("full-field safe update");

        assert!(tag_values_match(
            &values_for(&test_file.path),
            &TrackTagValues {
                title: request.title,
                artist: request.artist,
                album: request.album,
                album_artist: request.album_artist,
                genre: request.genre,
                year: request.year,
                track_number: request.track_number,
                disc_number: request.disc_number,
            }
        ));
        assert_decodable(&test_file.path);
        assert_no_sidecars(&test_file);
    }

    #[test]
    #[ignore = "requires CASSETTE_TAG_TEST_FLAC pointing to a disposable real FLAC copy"]
    fn unicode_values_round_trip_exactly() {
        let test_file = TestAudioFile::new("unicode");
        let mut request = request_for(&test_file.path);
        request.title = Some("テスト曲 ♫".to_owned());
        request.artist = Some("Beyoncé — 米津玄師".to_owned());
        request.album = Some("Crème brûlée № 7 ✨".to_owned());
        request.album_artist = Some("Álvaro + 宇多田ヒカル".to_owned());
        request.genre = Some("Électronique; 日本語; ♫".to_owned());

        update_track_tags_file(&test_file.path, &request).expect("Unicode safe update");

        let actual = values_for(&test_file.path);
        assert_eq!(actual.title, request.title);
        assert_eq!(actual.artist, request.artist);
        assert_eq!(actual.album, request.album);
        assert_eq!(actual.album_artist, request.album_artist);
        assert_eq!(actual.genre, request.genre);
        assert_decodable(&test_file.path);
        assert_no_sidecars(&test_file);
    }

    #[test]
    #[ignore = "requires CASSETTE_TAG_TEST_FLAC pointing to a disposable real FLAC copy"]
    fn blank_optional_field_is_removed_without_collateral_changes() {
        let test_file = TestAudioFile::new("blank_removal");
        let original_unrelated = unrelated_metadata(&test_file.path);
        let mut request = request_for(&test_file.path);
        request.album_artist = None;

        update_track_tags_file(&test_file.path, &request).expect("clear album artist");

        assert_eq!(values_for(&test_file.path).album_artist, None);
        assert_eq!(unrelated_metadata(&test_file.path), original_unrelated);
        assert_decodable(&test_file.path);
        assert_no_sidecars(&test_file);
    }

    #[test]
    #[ignore = "requires CASSETTE_TAG_TEST_FLAC pointing to a disposable real FLAC copy"]
    fn artwork_lyrics_comments_replaygain_musicbrainz_and_custom_fields_survive() {
        let test_file = TestAudioFile::new("preservation");
        add_preservation_metadata(&test_file.path);
        let original_unrelated = unrelated_metadata(&test_file.path);
        let mut request = request_for(&test_file.path);
        request.title = Some("Preservation edit".to_owned());
        request.genre = Some("Preserved Genre".to_owned());

        update_track_tags_file(&test_file.path, &request).expect("metadata preservation update");

        assert_eq!(unrelated_metadata(&test_file.path), original_unrelated);
        let tagged_file = read_tagged_file(&test_file.path).expect("reopen preserved metadata");
        let tag = tagged_file.primary_tag().expect("preserved primary tag");
        assert_eq!(
            tag.get_string(ItemKey::Comment),
            Some("Cassette preservation comment")
        );
        assert_eq!(
            tag.get_string(ItemKey::Lyrics),
            Some("Preserve these lyrics exactly")
        );
        assert_eq!(
            tag.get_string(ItemKey::ReplayGainTrackGain),
            Some("-7.25 dB")
        );
        assert_eq!(
            tag.get_string(ItemKey::ReplayGainTrackPeak),
            Some("0.987654")
        );
        assert_eq!(
            tag.get_string(ItemKey::MusicBrainzReleaseId),
            Some("aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee")
        );
        assert!(raw_vorbis_items(&test_file.path).contains(&(
            "CASSETTE_CUSTOM_FIELD".to_owned(),
            "preserve this unknown Vorbis field".to_owned(),
        )));
        assert_eq!(tag.pictures().len(), 1);
        assert_decodable(&test_file.path);
        assert_no_sidecars(&test_file);
    }

    #[test]
    #[ignore = "requires CASSETTE_TAG_TEST_FLAC pointing to a disposable real FLAC copy"]
    fn invalid_requests_are_rejected_before_file_modification() {
        let test_file = TestAudioFile::new("invalid");
        let original = fs::read(&test_file.path).expect("read baseline bytes");

        for invalid_request in [
            UpdateTrackTagsRequest {
                year: Some(0),
                ..request_for(&test_file.path)
            },
            UpdateTrackTagsRequest {
                track_number: Some(0),
                ..request_for(&test_file.path)
            },
            UpdateTrackTagsRequest {
                disc_number: Some(0),
                ..request_for(&test_file.path)
            },
            UpdateTrackTagsRequest {
                track_id: "  ".to_owned(),
                ..request_for(&test_file.path)
            },
        ] {
            assert!(update_track_tags_file(&test_file.path, &invalid_request).is_err());
            assert_eq!(
                fs::read(&test_file.path).expect("read rejected file"),
                original
            );
        }

        for invalid_json in [
            serde_json::json!({ "trackId": "track", "year": "not-a-year" }),
            serde_json::json!({ "trackId": "track", "discNumber": -2 }),
            serde_json::json!({ "trackId": "track", "trackNumber": 4.5 }),
        ] {
            assert!(serde_json::from_value::<UpdateTrackTagsRequest>(invalid_json).is_err());
        }

        assert_no_sidecars(&test_file);
    }

    #[test]
    #[ignore = "requires CASSETTE_TAG_TEST_FLAC pointing to a disposable real FLAC copy"]
    fn read_only_file_fails_intact_and_leaves_no_sidecars() {
        let test_file = TestAudioFile::new("readonly");
        let original = fs::read(&test_file.path).expect("read baseline bytes");
        let mut permissions = fs::metadata(&test_file.path)
            .expect("read permissions")
            .permissions();
        let mut request = request_for(&test_file.path);
        request.title = Some("must not be written".to_owned());
        permissions.set_readonly(true);
        fs::set_permissions(&test_file.path, permissions).expect("make disposable FLAC read-only");

        let result = update_track_tags_file(&test_file.path, &request);

        let mut restored_permissions = fs::metadata(&test_file.path)
            .expect("read read-only permissions")
            .permissions();
        restored_permissions.set_readonly(false);
        fs::set_permissions(&test_file.path, restored_permissions)
            .expect("restore disposable FLAC permissions");
        assert!(result
            .expect_err("read-only write must fail")
            .contains("read-only"));
        assert_eq!(
            fs::read(&test_file.path).expect("read intact file"),
            original
        );
        assert_no_sidecars(&test_file);
    }

    #[test]
    #[ignore = "requires CASSETTE_TAG_TEST_FLAC pointing to a disposable real FLAC copy"]
    fn replacement_failpoints_restore_original_and_clean_sidecars() {
        for stage in [
            TagWriteStage::AfterTemporaryVerification,
            TagWriteStage::AfterBackupCreated,
            TagWriteStage::BeforeEditedFileBecomesFinal,
            TagWriteStage::DuringFinalVerification,
        ] {
            let test_file = TestAudioFile::new(&format!("failpoint_{stage:?}"));
            let original = fs::read(&test_file.path).expect("read failpoint baseline");
            let mut request = request_for(&test_file.path);
            request.title = Some(format!("must roll back at {stage:?}"));
            let mut hook = |current_stage| {
                if current_stage == stage {
                    Err(format!("simulated {stage:?}"))
                } else {
                    Ok(())
                }
            };

            let error = safe_update_track_tags_with_hook(&test_file.path, &request, &mut hook)
                .expect_err("simulated replacement failure must be returned");

            assert!(error.contains("simulated"));
            assert_eq!(
                fs::read(&test_file.path).expect("read restored original"),
                original
            );
            read_tagged_file(&test_file.path).expect("restored original is readable");
            assert_decodable(&test_file.path);
            assert_no_sidecars(&test_file);
        }
    }

    #[test]
    #[ignore = "requires CASSETTE_TAG_TEST_FLAC pointing to a disposable real FLAC copy"]
    fn simulated_restore_failure_preserves_both_recovery_files() {
        let test_file = TestAudioFile::new("restore_failure");
        let original = fs::read(&test_file.path).expect("read restoration baseline");
        let mut request = request_for(&test_file.path);
        request.title = Some("edited recovery candidate".to_owned());
        let mut hook = |stage| {
            if matches!(
                stage,
                TagWriteStage::DuringFinalVerification | TagWriteStage::BeforeBackupRestore
            ) {
                Err(format!("simulated {stage:?}"))
            } else {
                Ok(())
            }
        };

        let error = safe_update_track_tags_with_hook(&test_file.path, &request, &mut hook)
            .expect_err("simulated restoration failure must be returned");
        assert!(error.contains("automatic restore failed"));
        assert_eq!(values_for(&test_file.path).title, request.title);
        let sidecars = test_file.sidecars();
        assert_eq!(sidecars.len(), 1, "the original backup must survive");
        let backup = sidecars
            .iter()
            .find(|path| path.to_string_lossy().contains(".backup.flac"))
            .expect("preserved backup")
            .clone();
        assert_eq!(fs::read(&backup).expect("read preserved backup"), original);
        assert_decodable(&backup);
        assert_decodable(&test_file.path);

        fs::rename(&backup, &test_file.path).expect("manually recover original from backup");
        assert_eq!(
            fs::read(&test_file.path).expect("read manually restored file"),
            original
        );
        assert_no_sidecars(&test_file);
    }

    #[test]
    #[ignore = "requires CASSETTE_TAG_TEST_FLAC pointing to a disposable real FLAC copy"]
    fn concurrent_write_guard_rejects_second_update_to_same_path() {
        let test_file = TestAudioFile::new("concurrent");
        let write_state = Arc::new(Mutex::new(TagWriteState::default()));
        let path_key = test_file.path.to_string_lossy().into_owned();
        let path = test_file.path.clone();
        let mut first_request = request_for(&path);
        first_request.title = Some("first guarded update".to_owned());
        let thread_state = Arc::clone(&write_state);
        let thread_key = path_key.clone();
        let (locked_sender, locked_receiver) = mpsc::sync_channel(0);
        let (continue_sender, continue_receiver) = mpsc::sync_channel(0);

        let first = thread::spawn(move || {
            let _guard = TagWriteGuard::new(&thread_state, thread_key).expect("first writer guard");
            locked_sender.send(()).expect("announce first guard");
            continue_receiver
                .recv()
                .expect("wait for concurrent attempt");
            update_track_tags_file(&path, &first_request)
        });
        locked_receiver.recv().expect("wait for first guard");

        let second_error = TagWriteGuard::new(&write_state, path_key)
            .err()
            .expect("second writer must be rejected");
        assert!(second_error.contains("already being edited"));
        continue_sender.send(()).expect("release first writer");
        first
            .join()
            .expect("first writer thread")
            .expect("first update succeeds");
        assert_eq!(
            values_for(&test_file.path).title.as_deref(),
            Some("first guarded update")
        );
        assert_no_sidecars(&test_file);
    }

    #[test]
    #[ignore = "requires CASSETTE_TAG_TEST_FLAC pointing to a disposable real FLAC copy"]
    fn actual_flac_content_is_used_when_extension_is_misleading() {
        let test_file = TestAudioFile::new("unsupported");
        let mut request = request_for(&test_file.path);
        request.title = Some("must not be written".to_owned());

        for extension in ["mp3", "ogg", "opus", "wav", "m4a"] {
            let unsupported_path = test_file
                .directory
                .join(format!("copied-track.{extension}"));
            fs::copy(&test_file.path, &unsupported_path)
                .expect("create unvalidated disposable copy");
            let original = fs::read(&unsupported_path).expect("read unvalidated baseline");
            update_track_tags_file(&unsupported_path, &request)
                .expect("actual FLAC content remains writable");
            assert_ne!(
                fs::read(&unsupported_path).expect("read updated file"),
                original
            );
        }
        assert_no_sidecars(&test_file);
    }

    #[test]
    #[ignore = "requires CASSETTE_TAG_TEST_FLAC pointing to a disposable real FLAC copy"]
    fn successful_rescan_updates_one_cache_row_and_returns_new_metadata() {
        let test_file = TestAudioFile::new("cache");
        let database_path = test_file.directory.join("temporary-library.sqlite3");
        let mut database = LibraryDatabase::open(database_path).expect("open temporary database");
        let scanned_at = 1_700_000_000;
        let (track, _) = track_from_path(test_file.path.clone(), scanned_at).expect("scan fixture");
        let original_path = track.file_path.clone();
        let original_id = track.id.clone();
        let mut initial_tracks = vec![track];
        database
            .replace_library(&test_file.directory, &mut initial_tracks, scanned_at)
            .expect("seed temporary cache");
        let mut request = request_for(&test_file.path);
        request.title = Some("Cache updated title".to_owned());
        request.artist = Some("Cache updated artist".to_owned());
        request.album = Some("Cache updated album".to_owned());
        request.album_artist = Some("Cache updated album artist".to_owned());
        request.genre = Some("Cache Genre".to_owned());

        update_track_tags_file(&test_file.path, &request).expect("write cache test tags");
        let mut returned_track =
            rescan_single_track_after_tag_write(&test_file.path, scanned_at + 1, None, None)
                .expect("rescan updated track");
        database
            .update_cached_track(&mut returned_track)
            .expect("update temporary cache row");

        let row_count: i64 = database
            .connection
            .query_row("SELECT COUNT(*) FROM tracks", [], |row| row.get(0))
            .expect("count temporary rows");
        let path_count: i64 = database
            .connection
            .query_row(
                "SELECT COUNT(*) FROM tracks WHERE file_path = ?1",
                [&original_path],
                |row| row.get(0),
            )
            .expect("count rows for unchanged path");
        let cached = database
            .track_by_id(&original_id)
            .expect("read updated cached track")
            .expect("updated track remains cached");

        assert_eq!(row_count, 1);
        assert_eq!(path_count, 1);
        assert_eq!(returned_track.id, original_id);
        assert_eq!(returned_track.file_path, original_path);
        assert_eq!(returned_track.title, "Cache updated title");
        assert_eq!(
            returned_track.artist.as_deref(),
            Some("Cache updated artist")
        );
        assert_eq!(returned_track.album.as_deref(), Some("Cache updated album"));
        assert_eq!(
            returned_track.album_artist.as_deref(),
            Some("Cache updated album artist")
        );
        assert_eq!(returned_track.genres, vec!["Cache Genre"]);
        assert_eq!(cached.title, returned_track.title);
        assert_eq!(cached.artist, returned_track.artist);
        assert_eq!(cached.album, returned_track.album);
        assert_eq!(cached.album_artist, returned_track.album_artist);
        assert_eq!(cached.genres, returned_track.genres);
        assert_eq!(cached.file_path, original_path);
        assert_decodable(&test_file.path);
        assert_no_sidecars(&test_file);
    }

    const SYNTHETIC_FLAC_BASE64: &str = "ZkxhQwAAACICQAJAAACTAACTAfQA8AAAAZCbGfA0kXS+fHG2JaA4ABUGhAAALg0AAABMYXZmNjIuMTIuMTAyAQAAABUAAABlbmNvZGVyPUxhdmY2Mi4xMi4xMDL/+HQIAAGPJEIAAAVr5rw0wAQAEMDh7cLIGEyZSywkJIZO9MkkkhQupZhhMmbeSYEkOaRJSSEhJQmJZzDCYS3TkhJIZ/oUJIQwmUs5kJCSeR0mQwOHtwsgYTJlLLCQkhk70ySSSFC6lmGEyZt5JgSQ5pElJISElCYlnMMJhLdOSEkhn+hQkhDCZSzmQkJJ5HSAo/4=";

    pub(super) fn synthetic_format_bytes(extension: &str) -> Vec<u8> {
        use base64::Engine;
        let encoded = match extension {
            "flac" => SYNTHETIC_FLAC_BASE64,
            "mp3" => include_str!("../test-fixtures/tag-edit-tone.mp3.base64"),
            "ogg" => include_str!("../test-fixtures/tag-edit-tone.ogg.base64"),
            "opus" => include_str!("../test-fixtures/tag-edit-tone.opus.base64"),
            "m4a" => include_str!("../test-fixtures/tag-edit-tone.m4a.base64"),
            _ => panic!("unknown embedded audio format"),
        };
        base64::engine::general_purpose::STANDARD
            .decode(encoded.trim())
            .expect("decode embedded synthetic audio")
    }

    pub(super) fn synthetic_pcm_wav() -> Vec<u8> {
        synthetic_pcm_wav_with_pcm_length(1600)
    }

    fn synthetic_pcm_wav_with_pcm_length(pcm_length: usize) -> Vec<u8> {
        let pcm = vec![0_u8; pcm_length];
        let mut wav = Vec::new();
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&(36 + pcm.len() as u32).to_le_bytes());
        wav.extend_from_slice(b"WAVEfmt ");
        wav.extend_from_slice(&16_u32.to_le_bytes());
        wav.extend_from_slice(&1_u16.to_le_bytes());
        wav.extend_from_slice(&1_u16.to_le_bytes());
        wav.extend_from_slice(&8000_u32.to_le_bytes());
        wav.extend_from_slice(&16000_u32.to_le_bytes());
        wav.extend_from_slice(&2_u16.to_le_bytes());
        wav.extend_from_slice(&16_u16.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&(pcm.len() as u32).to_le_bytes());
        wav.extend_from_slice(&pcm);
        wav
    }

    #[test]
    fn synthetic_six_format_tag_writes_round_trip_unicode_and_clear() {
        let directory = std::env::temp_dir().join(format!(
            "Cassette Six Format Tag Test-{}-{}",
            std::process::id(),
            unique_timestamp_nanos(),
        ));
        fs::create_dir(&directory).expect("create synthetic test directory");
        for extension in ["flac", "mp3", "ogg", "opus", "wav", "m4a"] {
            let path = directory.join(format!("track.{extension}"));
            let bytes = if extension == "wav" {
                synthetic_pcm_wav()
            } else {
                synthetic_format_bytes(extension)
            };
            fs::write(&path, bytes).expect("write synthetic audio");
            let actual_type = read_tagged_file(&path).expect("read fixture").file_type();
            assert!(
                detected_tag_format_label(actual_type)
                    .to_lowercase()
                    .contains(extension),
                "{extension}"
            );
            let request = UpdateTrackTagsRequest {
                track_id: path.to_string_lossy().into_owned(),
                title: Some("Café — 東京".to_owned()),
                artist: Some("Artist Original".to_owned()),
                album: Some("Synthetic Album".to_owned()),
                album_artist: Some("Ensemble".to_owned()),
                genre: Some("Ambient".to_owned()),
                year: Some(2026),
                track_number: Some(2),
                disc_number: Some(1),
            };
            update_track_tags_file(&path, &request)
                .unwrap_or_else(|error| panic!("{extension}: {error}"));
            let seeded =
                track_tag_values_from_file(&read_tagged_file(&path).expect("read Unicode tags"));
            assert_eq!(seeded.title.as_deref(), Some("Café — 東京"), "{extension}");

            let mut preservation_tag = read_tagged_file(&path)
                .expect("read synthetic tags")
                .primary_tag()
                .cloned()
                .expect("primary tag after seeding");
            preservation_tag.insert_text(ItemKey::Composer, "Preserved composer".to_owned());
            preservation_tag.insert_text(ItemKey::Lyrics, "Do not remove lyrics".to_owned());
            preservation_tag.insert_text(ItemKey::ReplayGainTrackGain, "-6.0 dB".to_owned());
            preservation_tag.set_track_total(12);
            preservation_tag.set_disk_total(2);
            preservation_tag.push_picture(
                Picture::unchecked(TEST_PNG.to_vec())
                    .pic_type(PictureType::CoverFront)
                    .mime_type(MimeType::Png)
                    .build(),
            );
            preservation_tag
                .save_to_path(&path, WriteOptions::default())
                .unwrap_or_else(|error| panic!("{extension} preservation seed: {error}"));
            if extension == "ogg" || extension == "opus" {
                let mut input = fs::File::open(&path).expect("open Ogg custom tag fixture");
                let comments = if extension == "ogg" {
                    VorbisFile::read_from(&mut input, ParseOptions::new())
                        .expect("read Vorbis fixture")
                        .vorbis_comments()
                        .clone()
                } else {
                    OpusFile::read_from(&mut input, ParseOptions::new())
                        .expect("read Opus fixture")
                        .vorbis_comments()
                        .clone()
                };
                let mut comments = comments;
                comments.insert(
                    "CASSETTE_CUSTOM".to_owned(),
                    "preserve this value".to_owned(),
                );
                comments
                    .save_to_path(&path, WriteOptions::default())
                    .expect("seed Ogg custom metadata");
            }

            let preservation_mask = TagFieldMask {
                title: true,
                genre: true,
                ..TagFieldMask::default()
            };
            let audio_before = audio_payload_fingerprint(&path).expect("hash original audio");
            let unrelated_before = unrelated_tag_snapshot(&path, preservation_mask)
                .expect("snapshot original unrelated tags");
            let mut changed = request.clone();
            changed.title = Some("Changed title".to_owned());
            changed.genre = None;
            update_track_tags_file_masked(&path, &changed, preservation_mask)
                .unwrap_or_else(|error| panic!("{extension} masked write: {error}"));
            assert_eq!(
                audio_payload_fingerprint(&path).expect("hash edited audio"),
                audio_before
            );
            assert_eq!(
                unrelated_tag_snapshot(&path, preservation_mask).expect("read unrelated tags"),
                unrelated_before,
                "{extension}",
            );
            let values =
                track_tag_values_from_file(&read_tagged_file(&path).expect("read edited tags"));
            assert_eq!(
                values.title.as_deref(),
                Some("Changed title"),
                "{extension}"
            );
            assert_eq!(
                values.artist.as_deref(),
                Some("Artist Original"),
                "{extension}"
            );
            assert_eq!(
                values.album.as_deref(),
                Some("Synthetic Album"),
                "{extension}"
            );
            assert_eq!(values.genre, None, "{extension}");
            assert_eq!(values.track_number, Some(2), "{extension}");
            if extension == "ogg" || extension == "opus" {
                let mut input = fs::File::open(&path).expect("reopen Ogg custom fixture");
                let custom = if extension == "ogg" {
                    VorbisFile::read_from(&mut input, ParseOptions::new())
                        .expect("read edited Vorbis")
                        .vorbis_comments()
                        .get("CASSETTE_CUSTOM")
                        .map(str::to_owned)
                } else {
                    OpusFile::read_from(&mut input, ParseOptions::new())
                        .expect("read edited Opus")
                        .vorbis_comments()
                        .get("CASSETTE_CUSTOM")
                        .map(str::to_owned)
                };
                assert_eq!(custom.as_deref(), Some("preserve this value"));
            }
        }
        fs::remove_dir_all(directory).expect("remove synthetic test directory");
    }

    #[test]
    fn editor_uses_container_content_when_extension_is_misleading() {
        let directory = std::env::temp_dir().join(format!(
            "Cassette Actual Container Test-{}-{}",
            std::process::id(),
            unique_timestamp_nanos(),
        ));
        fs::create_dir(&directory).expect("create content test directory");
        let path = directory.join("synthetic.mp3");
        fs::write(&path, synthetic_format_bytes("flac")).expect("write FLAC under MP3 extension");
        let tagged_file = read_tagged_file(&path).expect("inspect actual container");
        assert_eq!(tagged_file.file_type(), FileType::Flac);
        assert_eq!(
            tag_editing_assessment(&path, &tagged_file).plan,
            Some(TagWritePlan::FlacVorbis)
        );
        fs::remove_dir_all(directory).expect("remove content test directory");
    }

    #[test]
    fn id3_v23_and_wav_chunk_case_survive_edits() {
        let directory = std::env::temp_dir().join(format!(
            "Cassette ID3 Layout Test-{}-{}",
            std::process::id(),
            unique_timestamp_nanos(),
        ));
        fs::create_dir(&directory).expect("create ID3 test directory");
        for extension in ["mp3", "wav"] {
            let path = directory.join(format!("track.{extension}"));
            fs::write(
                &path,
                if extension == "wav" {
                    synthetic_pcm_wav()
                } else {
                    synthetic_format_bytes("mp3")
                },
            )
            .expect("write ID3 test audio");
            let request = UpdateTrackTagsRequest {
                track_id: path.to_string_lossy().into_owned(),
                title: Some("Original".to_owned()),
                artist: Some("Artist".to_owned()),
                album: None,
                album_artist: None,
                genre: None,
                year: None,
                track_number: None,
                disc_number: None,
            };
            update_track_tags_file(&path, &request).expect("seed ID3 tag");
            let mut id3 = if extension == "mp3" {
                let mut input = fs::File::open(&path).expect("open MP3");
                MpegFile::read_from(&mut input, ParseOptions::new())
                    .expect("read MP3")
                    .id3v2()
                    .cloned()
                    .expect("MP3 ID3 tag")
            } else {
                let mut input = fs::File::open(&path).expect("open WAV");
                WavFile::read_from(&mut input, ParseOptions::new())
                    .expect("read WAV")
                    .id3v2()
                    .cloned()
                    .expect("WAV ID3 tag")
            };
            let custom_frame_id = FrameId::Valid(Cow::Borrowed("XZZZ"));
            id3.insert(Frame::Binary(BinaryFrame::new(
                custom_frame_id.clone(),
                vec![0, 1, 2, 255, 42],
            )));
            id3.save_to_path(&path, id3_write_options(true).uppercase_id3v2_chunk(false))
                .expect("write version 2.3 tag");
            let baseline_audio = audio_payload_fingerprint(&path).expect("baseline audio");
            let plan =
                tag_editing_assessment(&path, &read_tagged_file(&path).expect("read layout"))
                    .plan
                    .expect("editable ID3 layout");
            if extension == "mp3" {
                assert_eq!(plan, TagWritePlan::MpegId3 { use_id3v23: true });
            } else {
                assert_eq!(
                    plan,
                    TagWritePlan::WavId3 {
                        use_id3v23: true,
                        uppercase_chunk: false
                    }
                );
            }
            let mut updated = request.clone();
            updated.title = Some("Changed".to_owned());
            update_track_tags_file_masked(
                &path,
                &updated,
                TagFieldMask {
                    title: true,
                    ..TagFieldMask::default()
                },
            )
            .expect("edit version 2.3 tag");
            assert_eq!(
                tag_editing_assessment(
                    &path,
                    &read_tagged_file(&path).expect("read edited layout")
                )
                .plan,
                Some(plan)
            );
            assert_eq!(
                audio_payload_fingerprint(&path).expect("updated audio"),
                baseline_audio
            );
            let reopened_id3 = if extension == "mp3" {
                MpegFile::read_from(
                    &mut fs::File::open(&path).expect("reopen MP3"),
                    ParseOptions::new(),
                )
                .expect("read edited MP3")
                .id3v2()
                .cloned()
                .expect("edited MP3 ID3")
            } else {
                WavFile::read_from(
                    &mut fs::File::open(&path).expect("reopen WAV"),
                    ParseOptions::new(),
                )
                .expect("read edited WAV")
                .id3v2()
                .cloned()
                .expect("edited WAV ID3")
            };
            assert_eq!(
                reopened_id3.get(&custom_frame_id),
                id3.get(&custom_frame_id)
            );
        }
        fs::remove_dir_all(directory).expect("remove ID3 test directory");
    }

    #[test]
    fn wav_unrelated_riff_chunk_is_preserved() {
        let directory = std::env::temp_dir().join(format!(
            "Cassette WAV Chunk Test-{}-{}",
            std::process::id(),
            unique_timestamp_nanos(),
        ));
        fs::create_dir(&directory).expect("create WAV chunk directory");
        let path = directory.join("with-custom-chunk.wav");
        let mut bytes = synthetic_pcm_wav();
        bytes.extend_from_slice(b"JUNK");
        bytes.extend_from_slice(&4_u32.to_le_bytes());
        bytes.extend_from_slice(b"keep");
        let riff_size = (bytes.len() - 8) as u32;
        bytes[4..8].copy_from_slice(&riff_size.to_le_bytes());
        fs::write(&path, &bytes).expect("write custom WAV chunk");
        let original_audio = audio_payload_fingerprint(&path).expect("hash WAV chunks");
        let request = UpdateTrackTagsRequest {
            track_id: path.to_string_lossy().into_owned(),
            title: Some("Edited WAV".to_owned()),
            artist: None,
            album: None,
            album_artist: None,
            genre: None,
            year: None,
            track_number: None,
            disc_number: None,
        };
        update_track_tags_file_masked(
            &path,
            &request,
            TagFieldMask {
                title: true,
                ..TagFieldMask::default()
            },
        )
        .expect("edit WAV with custom chunk");
        assert_eq!(
            audio_payload_fingerprint(&path).expect("hash preserved chunks"),
            original_audio
        );
        assert!(fs::read(&path)
            .expect("read WAV bytes")
            .windows(12)
            .any(|chunk| chunk == b"JUNK\x04\0\0\0keep"));
        fs::remove_dir_all(directory).expect("remove WAV chunk directory");
    }

    #[test]
    fn m4a_freeform_atom_survives_shared_field_edit() {
        let directory = std::env::temp_dir().join(format!(
            "Cassette M4A Custom Atom Test-{}-{}",
            std::process::id(),
            unique_timestamp_nanos(),
        ));
        fs::create_dir(&directory).expect("create M4A atom directory");
        let path = directory.join("custom.m4a");
        fs::write(&path, synthetic_format_bytes("m4a")).expect("write synthetic M4A");
        let mut file = Mp4File::read_from(
            &mut fs::File::open(&path).expect("open M4A"),
            ParseOptions::new(),
        )
        .expect("read M4A");
        let atom_id = AtomIdent::Freeform {
            mean: Cow::Borrowed("com.cassette.synthetic"),
            name: Cow::Borrowed("KEEP_THIS"),
        };
        let ilst = file.ilst_mut().expect("existing M4A item list");
        ilst.insert(Atom::new(
            atom_id.clone(),
            AtomData::UTF8("opaque custom value".to_owned()),
        ));
        ilst.save_to_path(&path, WriteOptions::default())
            .expect("seed freeform atom");
        let original_audio = audio_payload_fingerprint(&path).expect("hash original M4A audio");
        let request = UpdateTrackTagsRequest {
            track_id: path.to_string_lossy().into_owned(),
            title: Some("Edited M4A".to_owned()),
            artist: None,
            album: None,
            album_artist: None,
            genre: None,
            year: None,
            track_number: None,
            disc_number: None,
        };
        update_track_tags_file_masked(
            &path,
            &request,
            TagFieldMask {
                title: true,
                ..TagFieldMask::default()
            },
        )
        .expect("edit M4A title");
        let edited = Mp4File::read_from(
            &mut fs::File::open(&path).expect("reopen M4A"),
            ParseOptions::new(),
        )
        .expect("read edited M4A");
        assert_eq!(
            edited.ilst().expect("edited item list").get(&atom_id),
            file.ilst().expect("seeded item list").get(&atom_id)
        );
        assert_eq!(
            audio_payload_fingerprint(&path).expect("hash edited M4A audio"),
            original_audio
        );
        fs::remove_dir_all(directory).expect("remove M4A atom directory");
    }

    #[test]
    fn mp3_with_only_id3v1_remains_read_only() {
        let directory = std::env::temp_dir().join(format!(
            "Cassette Legacy MP3 Test-{}-{}",
            std::process::id(),
            unique_timestamp_nanos(),
        ));
        fs::create_dir(&directory).expect("create legacy MP3 directory");
        let path = directory.join("legacy.mp3");
        let source = synthetic_format_bytes("mp3");
        assert_eq!(&source[..3], b"ID3");
        let tag_size = source[6..10]
            .iter()
            .fold(0_usize, |size, byte| (size << 7) | (*byte as usize));
        let mut bytes = source[10 + tag_size..].to_vec();
        let mut id3v1 = [0_u8; 128];
        id3v1[..3].copy_from_slice(b"TAG");
        id3v1[3..9].copy_from_slice(b"Legacy");
        bytes.extend_from_slice(&id3v1);
        fs::write(&path, &bytes).expect("write ID3v1-only MP3");
        let assessment = tag_editing_assessment(
            &path,
            &read_tagged_file(&path).expect("read ID3v1-only file"),
        );
        assert!(assessment.plan.is_none());
        assert!(assessment
            .unsupported_reason
            .unwrap()
            .contains("ID3v1/APEv2"));
        assert_eq!(fs::read(&path).expect("read original MP3"), bytes);
        fs::remove_dir_all(directory).expect("remove legacy MP3 directory");
    }

    #[test]
    fn external_change_during_individual_edit_is_not_overwritten() {
        let directory = std::env::temp_dir().join(format!(
            "Cassette External Tag Change Test-{}-{}",
            std::process::id(),
            unique_timestamp_nanos(),
        ));
        fs::create_dir(&directory).expect("create external change directory");
        let path = directory.join("track.mp3");
        fs::write(&path, synthetic_format_bytes("mp3")).expect("write synthetic MP3");
        let request = UpdateTrackTagsRequest {
            track_id: path.to_string_lossy().into_owned(),
            title: Some("Cassette edit".to_owned()),
            artist: None,
            album: None,
            album_artist: None,
            genre: None,
            year: None,
            track_number: None,
            disc_number: None,
        };
        let mut externally_changed = Vec::new();
        let error = safe_update_track_tags_masked_with_hook(
            &path,
            &request,
            TagFieldMask {
                title: true,
                ..TagFieldMask::default()
            },
            &mut |stage| {
                if stage == TagWriteStage::AfterTemporaryVerification {
                    let mut bytes = fs::read(&path).expect("read file before external change");
                    bytes.extend_from_slice(b"external change");
                    fs::write(&path, &bytes).expect("simulate external modification");
                    externally_changed = bytes;
                }
                Ok(())
            },
        )
        .expect_err("external change must prevent replacement");
        assert!(error.contains("changed outside Cassette"));
        assert_eq!(
            fs::read(&path).expect("read externally changed file"),
            externally_changed
        );
        assert!(fs::read_dir(&directory)
            .expect("list test directory")
            .filter_map(Result::ok)
            .all(|entry| !entry.file_name().to_string_lossy().contains(".cassette-")));
        fs::remove_dir_all(directory).expect("remove external change directory");
    }

    struct SyntheticSixFormatAlbumFixture {
        directory: PathBuf,
        paths: Vec<PathBuf>,
        library: Mutex<LibraryDatabase>,
        writes: Mutex<TagWriteState>,
        album_id: String,
    }

    impl SyntheticSixFormatAlbumFixture {
        fn new() -> Self {
            let directory = std::env::temp_dir().join(format!(
                "Cassette Mixed Format Album Test-{}-{}",
                std::process::id(),
                unique_timestamp_nanos(),
            ));
            fs::create_dir(&directory).expect("create mixed album directory");
            let mut paths = Vec::new();
            for (index, extension) in ["flac", "mp3", "ogg", "opus", "wav", "m4a"]
                .into_iter()
                .enumerate()
            {
                let path = directory.join(format!("track-{:02}.{extension}", index + 1));
                let bytes = if extension == "wav" {
                    synthetic_pcm_wav_with_pcm_length(64_000)
                } else {
                    synthetic_format_bytes(extension)
                };
                fs::write(&path, bytes).expect("write mixed album track");
                update_track_tags_file(
                    &path,
                    &UpdateTrackTagsRequest {
                        track_id: path.to_string_lossy().into_owned(),
                        title: Some(format!("Format Track {}", index + 1)),
                        artist: Some(format!("Artist {}", index + 1)),
                        album: Some("Six Format Album".to_owned()),
                        album_artist: Some("Six Format Ensemble".to_owned()),
                        genre: Some("Original Genre".to_owned()),
                        year: Some(2026),
                        track_number: Some((index + 1) as u32),
                        disc_number: Some(1),
                    },
                )
                .unwrap_or_else(|error| panic!("seed {extension}: {error}"));
                paths.push(path);
            }
            let mut library = LibraryDatabase::open(directory.join("library.sqlite3"))
                .expect("open mixed album database");
            let scanned_at = unix_timestamp();
            let mut tracks = scan_audio_directory_root(&directory, scanned_at, None)
                .expect("scan mixed album library");
            assert_eq!(tracks.len(), 6);
            library
                .replace_library(&directory, &mut tracks, scanned_at)
                .expect("cache mixed album");
            let album_id = album_key_for_track(&tracks[0]);
            assert!(tracks
                .iter()
                .all(|track| album_key_for_track(track) == album_id));
            Self {
                directory,
                paths,
                library: Mutex::new(library),
                writes: Mutex::new(TagWriteState::default()),
                album_id,
            }
        }

        fn request(&self) -> UpdateAlbumTagsRequest {
            UpdateAlbumTagsRequest {
                album_id: self.album_id.clone(),
                album: TagFieldUpdate::Set("Edited Mixed Album".to_owned()),
                album_artist: TagFieldUpdate::Unchanged,
                artist: TagFieldUpdate::Unchanged,
                genre: TagFieldUpdate::Clear,
                year: TagFieldUpdate::Unchanged,
            }
        }

        fn run<F>(&self, hook: &mut F) -> Result<AlbumTagUpdateResult, String>
        where
            F: FnMut(AlbumBatchStage) -> Result<(), String>,
        {
            update_album_tags_batch_with_hook(
                &self.request(),
                &self.library,
                &self.writes,
                None,
                hook,
                &mut |_, _, _, _| {},
            )
        }
    }

    impl Drop for SyntheticSixFormatAlbumFixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.directory);
        }
    }

    fn synthetic_loaded_playback(path: &Path, paused: bool) -> Mutex<PlaybackState> {
        gst::init().expect("initialize synthetic playback");
        let playbin = gst::ElementFactory::make("playbin")
            .build()
            .expect("create synthetic playbin");
        let sink = gst::ElementFactory::make("fakesink")
            .property("sync", true)
            .build()
            .expect("create test-only audio sink");
        playbin.set_property("audio-sink", &sink);
        let mut playback = PlaybackState {
            playbin: Some(playbin),
            ..PlaybackState::default()
        };
        let file_path = path.to_string_lossy().into_owned();
        playback.play(&file_path).expect("load synthetic track");
        wait_for_gst_state(playback.playbin.as_ref().unwrap(), gst::State::Playing)
            .expect("synthetic track reaches playing");
        playback
            .seek(1.0, &file_path)
            .expect("seek synthetic track");
        if paused {
            playback.pause().expect("pause synthetic track");
            wait_for_gst_state(playback.playbin.as_ref().unwrap(), gst::State::Paused)
                .expect("synthetic track reaches paused");
        }
        Mutex::new(playback)
    }

    fn assert_restored_playback(playback: &Mutex<PlaybackState>, path: &Path, paused: bool) {
        let mut playback = playback.lock().expect("lock restored playback");
        playback.refresh().expect("refresh restored playback");
        let status = playback.status();
        assert_eq!(status.file_path.as_deref(), path.to_str());
        assert_eq!(status.is_playing, !paused);
        assert!(!status.has_ended);
        assert!(
            status.position_seconds >= 1.0,
            "position was lost: {status:?}"
        );
        playback.shutdown();
    }

    #[test]
    fn synthetic_loaded_track_edit_restores_playing_and_paused_sessions() {
        for paused in [false, true] {
            let directory = std::env::temp_dir().join(format!(
                "Cassette Loaded Tag Test-{}-{}",
                std::process::id(),
                unique_timestamp_nanos()
            ));
            fs::create_dir(&directory).expect("create disposable library");
            let path = directory.join("loaded track.wav");
            fs::write(&path, synthetic_pcm_wav_with_pcm_length(64_000))
                .expect("write disposable audio");
            let mut request = UpdateTrackTagsRequest {
                track_id: path.to_string_lossy().into_owned(),
                title: Some("Original title".to_owned()),
                artist: Some("Original artist".to_owned()),
                album: Some("Original album".to_owned()),
                album_artist: None,
                genre: None,
                year: None,
                track_number: None,
                disc_number: None,
            };
            update_track_tags_file(&path, &request).expect("seed synthetic tags");
            let original_audio = audio_payload_fingerprint(&path).expect("hash audio");
            let playback = synthetic_loaded_playback(&path, paused);
            request.title = Some("Edited title".to_owned());
            let mut release = None;
            let result = update_track_tags_file_masked_with_hook(
                &path,
                &request,
                TagFieldMask::all(),
                &mut |stage| {
                    if stage == TagWriteStage::AfterTemporaryVerification {
                        release =
                            release_playback_for_tag_edit(&playback, std::slice::from_ref(&path))?;
                        assert!(release.is_some(), "loaded file must be released");
                    }
                    Ok(())
                },
            );
            let restoration = release.take().expect("release was reached").restore();
            result.expect("replace loaded track");
            restoration.expect("restore playback");
            assert_eq!(
                track_tag_values_from_file(&read_tagged_file(&path).expect("read edited tags"))
                    .title
                    .as_deref(),
                Some("Edited title")
            );
            assert_eq!(
                audio_payload_fingerprint(&path).expect("hash preserved audio"),
                original_audio
            );
            assert_restored_playback(&playback, &path, paused);
            fs::remove_dir_all(directory).expect("remove disposable library");
        }
    }

    #[test]
    fn synthetic_loaded_track_failed_edit_restores_original_and_playback() {
        let directory = std::env::temp_dir().join(format!(
            "Cassette Loaded Failure Test-{}-{}",
            std::process::id(),
            unique_timestamp_nanos()
        ));
        fs::create_dir(&directory).expect("create disposable library");
        let path = directory.join("loaded failure.wav");
        fs::write(&path, synthetic_pcm_wav_with_pcm_length(64_000))
            .expect("write disposable audio");
        let request = UpdateTrackTagsRequest {
            track_id: path.to_string_lossy().into_owned(),
            title: Some("Original title".to_owned()),
            artist: None,
            album: None,
            album_artist: None,
            genre: None,
            year: None,
            track_number: None,
            disc_number: None,
        };
        update_track_tags_file(&path, &request).expect("seed synthetic tags");
        let original = fs::read(&path).expect("read original bytes");
        let playback = synthetic_loaded_playback(&path, true);
        let mut changed = request;
        changed.title = Some("Rejected title".to_owned());
        let mut release = None;
        let result = update_track_tags_file_masked_with_hook(
            &path,
            &changed,
            TagFieldMask::all(),
            &mut |stage| {
                match stage {
                    TagWriteStage::AfterTemporaryVerification => {
                        release =
                            release_playback_for_tag_edit(&playback, std::slice::from_ref(&path))?;
                    }
                    TagWriteStage::BeforeEditedFileBecomesFinal => {
                        return Err("controlled replacement failure".to_owned());
                    }
                    _ => {}
                }
                Ok(())
            },
        );
        let restoration = release.take().expect("release was reached").restore();
        assert!(result
            .expect_err("must reject controlled failure")
            .contains("controlled replacement failure"));
        restoration.expect("restore original playback");
        assert_eq!(fs::read(&path).expect("read restored bytes"), original);
        assert_restored_playback(&playback, &path, true);
        fs::remove_dir_all(directory).expect("remove disposable library");
    }

    #[test]
    fn synthetic_album_edit_releases_only_loaded_member_and_preserves_history() {
        let fixture = SyntheticSixFormatAlbumFixture::new();
        let loaded_path = fixture.paths[4].clone();
        let playback = synthetic_loaded_playback(&loaded_path, false);
        let first_id = fixture.paths[0].to_string_lossy().into_owned();
        fixture
            .library
            .lock()
            .expect("lock library")
            .record_play(&first_id, "before-loaded-album-edit")
            .expect("record existing history");
        let mut release = None;
        let result = update_album_tags_batch_with_hook(
            &fixture.request(),
            &fixture.library,
            &fixture.writes,
            None,
            &mut |stage| {
                if let AlbumBatchStage::BeforeBatchReplace(paths) = stage {
                    release = release_playback_for_tag_edit(&playback, &paths)?;
                    assert!(release.is_some(), "loaded album member must be released");
                }
                Ok(())
            },
            &mut |_, _, _, _| {},
        );
        let restoration = release.take().expect("release was reached").restore();
        assert_eq!(result.expect("album edit").outcome, "success");
        restoration.expect("restore album playback");
        assert_restored_playback(&playback, &loaded_path, false);
        let library = fixture.library.lock().expect("lock preserved history");
        assert_eq!(
            library
                .track_by_id(&first_id)
                .expect("look up track")
                .unwrap()
                .play_count,
            1
        );
    }

    #[test]
    fn synthetic_loaded_album_failure_rolls_back_and_restores_paused_session() {
        let fixture = SyntheticSixFormatAlbumFixture::new();
        let originals = fixture
            .paths
            .iter()
            .map(|path| fs::read(path).unwrap())
            .collect::<Vec<_>>();
        let loaded_path = fixture.paths[4].clone();
        let playback = synthetic_loaded_playback(&loaded_path, true);
        let mut release = None;
        let result = update_album_tags_batch_with_hook(
            &fixture.request(),
            &fixture.library,
            &fixture.writes,
            None,
            &mut |stage| {
                match stage {
                    AlbumBatchStage::BeforeBatchReplace(paths) => {
                        release = release_playback_for_tag_edit(&playback, &paths)?;
                    }
                    AlbumBatchStage::AfterReplace(4) => {
                        return Err("controlled loaded-album failure".to_owned());
                    }
                    _ => {}
                }
                Ok(())
            },
            &mut |_, _, _, _| {},
        )
        .expect("structured batch failure");
        release
            .take()
            .expect("loaded album member was released")
            .restore()
            .expect("restore paused playback");
        assert_eq!(result.outcome, "rolled_back");
        for (path, original) in fixture.paths.iter().zip(originals) {
            assert_eq!(fs::read(path).expect("read rolled-back track"), original);
        }
        assert_restored_playback(&playback, &loaded_path, true);
    }

    #[test]
    fn synthetic_album_edit_does_not_release_unrelated_playback() {
        let fixture = SyntheticSixFormatAlbumFixture::new();
        let unrelated = fixture.directory.join("unrelated.wav");
        fs::write(&unrelated, synthetic_pcm_wav_with_pcm_length(64_000))
            .expect("write unrelated disposable track");
        let playback = synthetic_loaded_playback(&unrelated, false);
        let result = update_album_tags_batch_with_hook(
            &fixture.request(),
            &fixture.library,
            &fixture.writes,
            None,
            &mut |stage| {
                if let AlbumBatchStage::BeforeBatchReplace(paths) = stage {
                    assert!(release_playback_for_tag_edit(&playback, &paths)?.is_none());
                }
                Ok(())
            },
            &mut |_, _, _, _| {},
        )
        .expect("edit unrelated album");
        assert_eq!(result.outcome, "success");
        assert_restored_playback(&playback, &unrelated, false);
    }

    #[test]
    fn mixed_six_format_album_updates_preserve_per_track_artists_and_history() {
        let fixture = SyntheticSixFormatAlbumFixture::new();
        let before_audio = fixture
            .paths
            .iter()
            .map(|path| audio_payload_fingerprint(path).expect("hash original audio"))
            .collect::<Vec<_>>();
        let first_track_id = {
            let mut library = fixture.library.lock().expect("lock mixed album library");
            let tracks = cached_album_tracks(&library, &fixture.album_id).expect("album tracks");
            let first_track_id = tracks[0].id.clone();
            assert!(library
                .toggle_favorite(&first_track_id)
                .expect("favorite track"));
            library
                .record_play(&first_track_id, "mixed-format-play-1")
                .expect("record play");
            let playlist = library
                .create_playlist("Mixed Format Playlist")
                .expect("create playlist");
            library
                .add_track_to_playlist(&playlist.id, &first_track_id)
                .expect("add playlist track");
            first_track_id
        };
        let result = fixture
            .run(&mut |_| Ok(()))
            .expect("update mixed format album");
        assert_eq!(result.outcome, "success");
        assert_eq!(result.updated_tracks.len(), 6);
        for (index, path) in fixture.paths.iter().enumerate() {
            let values =
                track_tag_values_from_file(&read_tagged_file(path).expect("read updated file"));
            assert_eq!(values.album.as_deref(), Some("Edited Mixed Album"));
            assert_eq!(values.genre, None);
            assert_eq!(
                values.artist.as_deref(),
                Some(format!("Artist {}", index + 1).as_str())
            );
            assert_eq!(
                audio_payload_fingerprint(path).expect("hash updated audio"),
                before_audio[index]
            );
        }
        let library = fixture.library.lock().expect("reopen mixed album library");
        let track = library
            .track_by_id(&first_track_id)
            .expect("look up track")
            .expect("track still exists");
        assert!(track.is_favorite);
        assert_eq!(track.play_count, 1);
        assert_eq!(
            library
                .playlist_track_ids(&library.playlists().expect("playlists")[0].id)
                .expect("playlist tracks")
                .len(),
            1
        );
    }

    #[test]
    fn mixed_six_format_album_failure_restores_all_original_files() {
        let fixture = SyntheticSixFormatAlbumFixture::new();
        let originals = fixture
            .paths
            .iter()
            .map(|path| fs::read(path).expect("original bytes"))
            .collect::<Vec<_>>();
        let result = fixture
            .run(&mut |stage| {
                if stage == AlbumBatchStage::AfterReplace(1) {
                    Err("injected mixed format failure".to_owned())
                } else {
                    Ok(())
                }
            })
            .expect("structured batch failure");
        assert_eq!(result.outcome, "rolled_back");
        for (path, original) in fixture.paths.iter().zip(originals) {
            assert_eq!(fs::read(path).expect("restored file"), original);
        }
    }

    #[test]
    fn mixed_album_excludes_read_only_track_and_updates_the_rest() {
        let fixture = SyntheticSixFormatAlbumFixture::new();
        let excluded = &fixture.paths[2];
        let original = fs::read(excluded).expect("read excluded track");
        let original_permissions = fs::metadata(excluded)
            .expect("excluded file metadata")
            .permissions();
        let mut permissions = original_permissions.clone();
        permissions.set_readonly(true);
        fs::set_permissions(excluded, permissions).expect("make test file read-only");
        let assessment = tag_editing_assessment(
            excluded,
            &read_tagged_file(excluded).expect("read excluded tags"),
        );
        assert!(assessment.plan.is_none());
        assert!(assessment.unsupported_reason.unwrap().contains("read-only"));
        let result = fixture
            .run(&mut |_| Ok(()))
            .expect("update editable subset");
        assert_eq!(result.outcome, "success");
        assert_eq!(result.updated_tracks.len(), 5);
        assert_eq!(
            fs::read(excluded).expect("read unchanged excluded track"),
            original
        );
        fs::set_permissions(excluded, original_permissions).expect("restore test file permissions");
    }

    struct SyntheticAlbumFixture {
        directory: PathBuf,
        library: Mutex<LibraryDatabase>,
        writes: Mutex<TagWriteState>,
        album_id: String,
        flac_paths: Vec<PathBuf>,
        excluded_path: PathBuf,
    }

    impl SyntheticAlbumFixture {
        fn new() -> Self {
            use base64::Engine;

            let directory = std::env::temp_dir().join(format!(
                "Cassette Synthetic Album Batch Test-{}-{}",
                std::process::id(),
                unique_timestamp_nanos(),
            ));
            fs::create_dir(&directory).expect("create synthetic album directory");
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(SYNTHETIC_FLAC_BASE64)
                .expect("decode embedded synthetic FLAC");
            let mut flac_paths = Vec::new();

            for index in 1..=2 {
                let path = directory.join(format!("track-{index:02}.flac"));
                fs::write(&path, &bytes).expect("write synthetic FLAC");
                let request = UpdateTrackTagsRequest {
                    track_id: path.to_string_lossy().into_owned(),
                    title: Some(format!("Synthetic Track {index}")),
                    artist: Some(format!("Artist {index}")),
                    album: Some("Mixed Source Album".to_owned()),
                    album_artist: Some("Synthetic Ensemble".to_owned()),
                    genre: Some(if index == 1 { "Ambient" } else { "Electronic" }.to_owned()),
                    year: Some(if index == 1 { 2024 } else { 2025 }),
                    track_number: Some(index),
                    disc_number: Some(1),
                };
                update_track_tags_file(&path, &request).expect("seed synthetic FLAC tags");
                flac_paths.push(path);
            }
            add_preservation_metadata(&flac_paths[0]);

            let excluded_path = directory.join("read-only-format.wav");
            fs::write(&excluded_path, synthetic_pcm_wav()).expect("write synthetic WAV fixture");
            let excluded_request = UpdateTrackTagsRequest {
                track_id: excluded_path.to_string_lossy().into_owned(),
                title: Some("Excluded Track".to_owned()),
                artist: Some("Artist 3".to_owned()),
                album: Some("Mixed Source Album".to_owned()),
                album_artist: Some("Synthetic Ensemble".to_owned()),
                genre: Some("Ambient".to_owned()),
                year: Some(2024),
                track_number: Some(3),
                disc_number: Some(1),
            };
            let mut riff_tag = Tag::new(TagType::RiffInfo);
            apply_generic_tag_update_request(&mut riff_tag, &excluded_request, TagFieldMask::all());
            riff_tag
                .save_to_path(&excluded_path, WriteOptions::default())
                .expect("seed RIFF INFO-only WAV fixture");

            let database_path = directory.join("library.sqlite3");
            let mut library = LibraryDatabase::open(database_path).expect("open synthetic library");
            let scanned_at = unix_timestamp();
            let mut tracks = scan_audio_directory_root(&directory, scanned_at, None)
                .expect("scan synthetic album");
            assert_eq!(tracks.len(), 3);
            if let Some(excluded) = tracks.iter_mut().find(|track| track.extension == "wav") {
                excluded.title = "Excluded Track".to_owned();
                excluded.artist = Some("Artist 3".to_owned());
                excluded.album = Some("Mixed Source Album".to_owned());
                excluded.album_artist = Some("Synthetic Ensemble".to_owned());
                excluded.genres = vec!["Ambient".to_owned()];
                excluded.year = Some(2024);
                excluded.track_number = Some(3);
                excluded.disc_number = Some(1);
            }
            library
                .replace_library(&directory, &mut tracks, scanned_at)
                .expect("seed synthetic library cache");
            let album_id = tracks
                .iter()
                .find(|track| track.extension == "flac")
                .map(album_key_for_track)
                .expect("synthetic FLAC album key");

            Self {
                directory,
                library: Mutex::new(library),
                writes: Mutex::new(TagWriteState::default()),
                album_id,
                flac_paths,
                excluded_path,
            }
        }

        fn request(&self) -> UpdateAlbumTagsRequest {
            UpdateAlbumTagsRequest {
                album_id: self.album_id.clone(),
                album: TagFieldUpdate::Set("Retagged Album".to_owned()),
                album_artist: TagFieldUpdate::Set("Retagged Ensemble".to_owned()),
                artist: TagFieldUpdate::Unchanged,
                genre: TagFieldUpdate::Set("Post-Rock; Test".to_owned()),
                year: TagFieldUpdate::Set(2030),
            }
        }

        fn sidecars(&self) -> Vec<PathBuf> {
            fs::read_dir(&self.directory)
                .expect("read synthetic fixture directory")
                .filter_map(Result::ok)
                .map(|entry| entry.path())
                .filter(|path| {
                    path.file_name()
                        .and_then(|name| name.to_str())
                        .is_some_and(|name| name.contains(".cassette-"))
                })
                .collect()
        }
    }

    impl Drop for SyntheticAlbumFixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.directory);
        }
    }

    fn synthetic_audio_frames(path: &Path) -> Vec<u8> {
        let bytes = fs::read(path).expect("read synthetic FLAC bytes");
        assert_eq!(&bytes[..4], b"fLaC");
        let mut offset = 4;
        loop {
            let header = bytes[offset];
            let is_last = header & 0x80 != 0;
            let length = ((bytes[offset + 1] as usize) << 16)
                | ((bytes[offset + 2] as usize) << 8)
                | bytes[offset + 3] as usize;
            offset += 4 + length;
            if is_last {
                break;
            }
        }
        bytes[offset..].to_vec()
    }

    fn run_synthetic_album_update<F>(
        fixture: &SyntheticAlbumFixture,
        request: &UpdateAlbumTagsRequest,
        hook: &mut F,
    ) -> Result<AlbumTagUpdateResult, String>
    where
        F: FnMut(AlbumBatchStage) -> Result<(), String>,
    {
        update_album_tags_batch_with_hook(
            request,
            &fixture.library,
            &fixture.writes,
            None,
            hook,
            &mut |_, _, _, _| {},
        )
    }

    #[test]
    fn synthetic_album_batch_reports_mixed_values_and_excludes_riff_info_only_wav() {
        let fixture = SyntheticAlbumFixture::new();
        let library = fixture.library.lock().expect("lock synthetic library");
        let tracks = cached_album_tracks(&library, &fixture.album_id).expect("resolve album");
        drop(library);
        let values = tracks
            .iter()
            .filter(|track| {
                let path = Path::new(&track.file_path);
                tag_editing_assessment(path, &read_tagged_file(path).expect("read tagged fixture"))
                    .plan
                    .is_some()
            })
            .map(|track| {
                track_tag_values_from_file(
                    &read_tagged_file(Path::new(&track.file_path)).expect("read synthetic tags"),
                )
            })
            .collect::<Vec<_>>();
        let shared = shared_album_tag_values(&values);

        assert!(!shared.album.mixed);
        assert_eq!(shared.album.value.as_deref(), Some("Mixed Source Album"));
        assert!(shared.artist.mixed);
        assert!(shared.genre.mixed);
        assert!(shared.year.mixed);
        assert!(tag_editing_assessment(
            &fixture.excluded_path,
            &read_tagged_file(&fixture.excluded_path).expect("read excluded WAV"),
        )
        .plan
        .is_none());
    }

    #[test]
    fn synthetic_album_batch_preserves_audio_unrelated_tags_identity_and_history() {
        let fixture = SyntheticAlbumFixture::new();
        let original_frames = fixture
            .flac_paths
            .iter()
            .map(|path| synthetic_audio_frames(path))
            .collect::<Vec<_>>();
        let original_unrelated = unrelated_metadata(&fixture.flac_paths[0]);
        let original_excluded =
            fs::read(&fixture.excluded_path).expect("read excluded fixture baseline");
        let (first_id, playlist_id) = {
            let mut library = fixture.library.lock().expect("lock synthetic library");
            let tracks = cached_album_tracks(&library, &fixture.album_id).expect("resolve album");
            let first_id = tracks[0].id.clone();
            assert!(library.toggle_favorite(&first_id).expect("favorite track"));
            library
                .record_play(&first_id, "synthetic-album-play-1")
                .expect("record first play");
            library
                .record_play(&first_id, "synthetic-album-play-2")
                .expect("record second play");
            let playlist = library
                .create_playlist("Synthetic Album Preservation")
                .expect("create preservation playlist");
            library
                .add_track_to_playlist(&playlist.id, &first_id)
                .expect("add preservation playlist track");
            (first_id, playlist.id)
        };

        let result = run_synthetic_album_update(&fixture, &fixture.request(), &mut |_| Ok(()))
            .expect("run synthetic album update");
        assert_eq!(result.outcome, "success");
        assert_eq!(result.updated_tracks.len(), 2);
        assert!(result
            .track_results
            .iter()
            .all(|result| result.status == "updated"));

        for (index, path) in fixture.flac_paths.iter().enumerate() {
            let values = values_for(path);
            assert_eq!(values.title, Some(format!("Synthetic Track {}", index + 1)));
            assert_eq!(values.artist, Some(format!("Artist {}", index + 1)));
            assert_eq!(values.album.as_deref(), Some("Retagged Album"));
            assert_eq!(values.album_artist.as_deref(), Some("Retagged Ensemble"));
            assert_eq!(values.genre.as_deref(), Some("Post-Rock; Test"));
            assert_eq!(values.year, Some(2030));
            assert_eq!(values.track_number, Some((index + 1) as u32));
            assert_eq!(values.disc_number, Some(1));
            assert_eq!(synthetic_audio_frames(path), original_frames[index]);
        }
        assert_eq!(
            unrelated_metadata(&fixture.flac_paths[0]),
            original_unrelated
        );
        assert_eq!(
            fs::read(&fixture.excluded_path).expect("read excluded fixture"),
            original_excluded
        );

        let library = fixture
            .library
            .lock()
            .expect("lock updated synthetic library");
        let cache = library.load_cache().expect("load updated synthetic cache");
        assert_eq!(cache.tracks.len(), 3);
        let preserved = cache
            .tracks
            .iter()
            .find(|track| track.id == first_id)
            .expect("preserved track identity");
        assert!(preserved.is_favorite);
        assert_eq!(preserved.play_count, 2);
        let detailed_play_events: i64 = library
            .connection
            .query_row(
                "SELECT COUNT(*) FROM track_play_events WHERE track_id = ?1",
                [&first_id],
                |row| row.get(0),
            )
            .expect("count preserved detailed play events");
        assert_eq!(detailed_play_events, 2);
        assert_eq!(
            library
                .playlist_by_id(&playlist_id)
                .expect("preserved playlist")
                .track_ids,
            vec![first_id]
        );
        let moved_album_id = album_key_for_track(
            result
                .updated_tracks
                .first()
                .expect("updated album has a representative track"),
        );
        let moved_tracks = cached_album_tracks(&library, &moved_album_id)
            .expect("edited FLACs moved to their new album group");
        assert_eq!(moved_tracks.len(), 2);
        assert!(moved_tracks.iter().all(|track| track.extension == "flac"));
        let old_group = cached_album_tracks(&library, &fixture.album_id)
            .expect("excluded format stays in its original album group");
        assert_eq!(old_group.len(), 1);
        assert_eq!(
            old_group[0].file_path,
            fixture.excluded_path.to_string_lossy().into_owned()
        );
        assert!(fixture.sidecars().is_empty());
    }

    #[test]
    fn synthetic_album_batch_explicit_clear_only_removes_selected_field() {
        let fixture = SyntheticAlbumFixture::new();
        let mut request = fixture.request();
        request.album = TagFieldUpdate::Unchanged;
        request.album_artist = TagFieldUpdate::Unchanged;
        request.genre = TagFieldUpdate::Clear;
        request.year = TagFieldUpdate::Unchanged;

        let result = run_synthetic_album_update(&fixture, &request, &mut |_| Ok(()))
            .expect("clear shared genre");
        assert_eq!(result.outcome, "success");
        for (index, path) in fixture.flac_paths.iter().enumerate() {
            let values = values_for(path);
            assert_eq!(values.genre, None);
            assert_eq!(values.album.as_deref(), Some("Mixed Source Album"));
            assert_eq!(values.artist, Some(format!("Artist {}", index + 1)));
            assert_eq!(values.track_number, Some((index + 1) as u32));
        }
    }

    #[test]
    fn synthetic_album_batch_rejects_an_unchanged_request_without_writing() {
        let fixture = SyntheticAlbumFixture::new();
        let originals = fixture
            .flac_paths
            .iter()
            .map(|path| fs::read(path).expect("read unchanged-request baseline"))
            .collect::<Vec<_>>();
        let request = UpdateAlbumTagsRequest {
            album_id: fixture.album_id.clone(),
            album: TagFieldUpdate::Unchanged,
            album_artist: TagFieldUpdate::Unchanged,
            artist: TagFieldUpdate::Unchanged,
            genre: TagFieldUpdate::Unchanged,
            year: TagFieldUpdate::Unchanged,
        };

        let error = run_synthetic_album_update(&fixture, &request, &mut |_| Ok(()))
            .expect_err("unchanged request must not enter the write path");
        assert!(error.contains("Choose at least one"));
        for (path, original) in fixture.flac_paths.iter().zip(originals) {
            assert_eq!(fs::read(path).expect("read unchanged fixture"), original);
        }
        assert!(fixture.sidecars().is_empty());
    }

    #[test]
    fn synthetic_album_batch_preflights_every_target_before_writing() {
        let fixture = SyntheticAlbumFixture::new();
        let first_original = fs::read(&fixture.flac_paths[0]).expect("read first baseline");
        let mut second_external = fs::read(&fixture.flac_paths[1]).expect("read second baseline");
        second_external.push(0);
        fs::write(&fixture.flac_paths[1], &second_external)
            .expect("simulate external edit before preflight");

        let error = run_synthetic_album_update(&fixture, &fixture.request(), &mut |_| Ok(()))
            .expect_err("externally changed target must fail the whole preflight");
        assert!(error.contains("changed outside Cassette"));
        assert_eq!(
            fs::read(&fixture.flac_paths[0]).expect("read first track"),
            first_original
        );
        assert_eq!(
            fs::read(&fixture.flac_paths[1]).expect("read external track"),
            second_external
        );
        assert!(fixture.sidecars().is_empty());
    }

    #[test]
    fn synthetic_album_batch_rechecks_external_changes_before_each_replacement() {
        let fixture = SyntheticAlbumFixture::new();
        let first_original = fs::read(&fixture.flac_paths[0]).expect("read first baseline");
        let mut second_external = fs::read(&fixture.flac_paths[1]).expect("read second baseline");
        second_external.push(0);
        let second_path = fixture.flac_paths[1].clone();
        let external_bytes = second_external.clone();
        let mut hook = move |stage| {
            if stage == AlbumBatchStage::BeforeReplace(1) {
                fs::write(&second_path, &external_bytes)
                    .map_err(|error| format!("could not simulate external edit: {error}"))?;
            }
            Ok(())
        };

        let result = run_synthetic_album_update(&fixture, &fixture.request(), &mut hook)
            .expect("external-change failure returns structured result");
        assert_eq!(result.outcome, "rolled_back");
        assert_eq!(
            fs::read(&fixture.flac_paths[0]).expect("read restored first fixture"),
            first_original
        );
        assert_eq!(
            fs::read(&fixture.flac_paths[1]).expect("read externally changed fixture"),
            second_external
        );
        let library = fixture.library.lock().expect("lock unchanged library");
        assert!(cached_album_tracks(&library, &fixture.album_id).is_ok());
        assert!(fixture.sidecars().is_empty());
    }

    #[test]
    fn synthetic_album_batch_controlled_failure_rolls_back_every_written_file() {
        let fixture = SyntheticAlbumFixture::new();
        let originals = fixture
            .flac_paths
            .iter()
            .map(|path| fs::read(path).expect("read rollback baseline"))
            .collect::<Vec<_>>();
        let mut hook = |stage| {
            if stage == AlbumBatchStage::AfterReplace(1) {
                Err("simulated second-file verification failure".to_owned())
            } else {
                Ok(())
            }
        };

        let result = run_synthetic_album_update(&fixture, &fixture.request(), &mut hook)
            .expect("controlled failure returns structured result");
        assert_eq!(result.outcome, "rolled_back");
        assert!(result.updated_tracks.is_empty());
        assert!(result
            .track_results
            .iter()
            .filter(|result| result.track_id.ends_with(".flac"))
            .all(|result| result.status == "rolled_back"));
        for (path, original) in fixture.flac_paths.iter().zip(originals) {
            assert_eq!(fs::read(path).expect("read rolled-back fixture"), original);
        }
        let library = fixture.library.lock().expect("lock rolled-back library");
        assert!(cached_album_tracks(&library, &fixture.album_id).is_ok());
        assert!(fixture.sidecars().is_empty());
    }

    #[test]
    fn synthetic_album_batch_reports_and_retains_backup_when_rollback_fails() {
        let fixture = SyntheticAlbumFixture::new();
        let originals = fixture
            .flac_paths
            .iter()
            .map(|path| fs::read(path).expect("read recovery baseline"))
            .collect::<Vec<_>>();
        let mut hook = |stage| match stage {
            AlbumBatchStage::AfterReplace(1) => {
                Err("simulated second-file verification failure".to_owned())
            }
            AlbumBatchStage::BeforeRollback(1) => {
                Err("simulated automatic rollback failure".to_owned())
            }
            _ => Ok(()),
        };

        let result = run_synthetic_album_update(&fixture, &fixture.request(), &mut hook)
            .expect("rollback failure returns a structured recovery result");
        assert_eq!(result.outcome, "recovery_required");
        let recovery = result
            .track_results
            .iter()
            .find(|result| result.status == "recovery_required")
            .expect("failed rollback is identified precisely");
        let backup_path = PathBuf::from(
            recovery
                .backup_path
                .as_deref()
                .expect("retained original backup path is reported"),
        );
        let recovery_path = PathBuf::from(
            recovery
                .recovery_path
                .as_deref()
                .expect("edited recovery-copy path is reported"),
        );
        assert!(backup_path.is_file());
        assert!(recovery_path.is_file());
        assert_eq!(
            fs::read(&backup_path).expect("read retained original backup"),
            originals[1]
        );
        assert_ne!(
            fs::read(&recovery_path).expect("read retained edited recovery copy"),
            originals[1]
        );
        assert_eq!(
            fs::read(&fixture.flac_paths[0]).expect("read automatically restored first track"),
            originals[0]
        );

        fs::remove_file(&recovery_path).expect("remove disposable edited recovery file");
        fs::rename(&backup_path, &fixture.flac_paths[1])
            .expect("recover original from retained backup");
        assert_eq!(
            fs::read(&fixture.flac_paths[1]).expect("read manually recovered fixture"),
            originals[1]
        );
        assert!(fixture.sidecars().is_empty());
    }
}

#[cfg(test)]
mod platform_path_tests {
    use super::*;

    struct TestDirectory(PathBuf);

    impl TestDirectory {
        fn new(label: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "cassette-{label}-{}-{}",
                std::process::id(),
                unique_timestamp_nanos()
            ));
            fs::create_dir_all(&path).expect("create platform-path test directory");
            Self(path)
        }
    }

    impl Drop for TestDirectory {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn canonical_containment_accepts_unicode_inside_root_and_rejects_sibling() {
        let parent = TestDirectory::new("containment");
        let root = parent.0.join("Library ü");
        let inside_dir = root.join("Björk").join("東京");
        let inside = inside_dir.join("Jóga.flac");
        let outside = parent.0.join("Library ü backup").join("Jóga.flac");

        fs::create_dir_all(&inside_dir).expect("create Unicode library folders");
        fs::create_dir_all(outside.parent().expect("outside parent"))
            .expect("create sibling folder");
        fs::write(&inside, b"test").expect("create inside file");
        fs::write(&outside, b"test").expect("create sibling file");

        let canonical_root = root.canonicalize().expect("canonicalize root");
        let canonical_inside = inside.canonicalize().expect("canonicalize inside file");
        let canonical_outside = outside.canonicalize().expect("canonicalize sibling file");

        assert!(canonical_path_is_within_root(
            &canonical_inside,
            &canonical_root
        ));
        assert!(!canonical_path_is_within_root(
            &canonical_outside,
            &canonical_root
        ));
    }

    #[test]
    fn sidecar_for_unicode_track_stays_beside_original() {
        let directory = TestDirectory::new("sidecar-unicode");
        let track = directory.0.join("Música 東京.flac");
        fs::write(&track, b"test").expect("create Unicode track");

        let sidecar = unique_sidecar_path(&track, "tmp").expect("allocate sidecar name");

        assert_eq!(sidecar.parent(), track.parent());
        assert!(!sidecar.exists());
        assert!(sidecar
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| {
                name.starts_with(".cassette-tag-") && name.ends_with(".tmp.flac")
            }));
    }
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_process::init())
        .manage(Mutex::new(PlaybackState::default()))
        .manage(Mutex::new(VideoPlaybackState::default()))
        .manage(Mutex::new(TagWriteState::default()))
        .manage(LibraryScanLock::default())
        .manage(LinuxPlaybackNotificationState::new())
        .setup(|app| {
            let db_path = app
                .path()
                .app_data_dir()
                .map(|path| path.join("library.sqlite3"))
                .map_err(|error| format!("Could not find the library data folder: {error}"));
            let library = LibraryDatabase::open_startup(db_path).map_err(io::Error::other)?;
            let media_controls = MediaControls::new(app.handle().clone());

            app.manage(Mutex::new(library));
            app.manage(media_controls);

            updates::initialize(app.handle());

            Ok(())
        })
        .on_window_event(|window, event| {
            if matches!(event, tauri::WindowEvent::CloseRequested { .. }) {
                cleanup_playback_for_exit(window.app_handle());
            }
        })
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_opener::init())
        .invoke_handler(tauri::generate_handler![
            get_platform_capabilities,
            updates::get_update_runtime_info,
            updates::get_appimage_menu_status,
            updates::add_appimage_to_menu,
            updates::remove_appimage_from_menu,
            updates::check_cassette_update,
            updates::install_cassette_update,
            get_library_cache,
            send_linux_playback_notification,
            get_video_library,
            scan_video_folder,
            update_video_info,
            update_video_progress,
            play_video,
            pause_video,
            resume_video,
            stop_video,
            seek_video,
            set_video_volume,
            get_video_position,
            get_video_state,
            bring_video_window_to_front,
            fullscreen_video_window,
            close_video_window,
            get_video_codec_info,
            detect_dvd,
            scan_dvd_titles,
            import_dvd_title,
            scan_library,
            library_scan::scan_library_folders,
            get_track_tag_editor_data,
            get_album_tag_editor_data,
            update_track_tags,
            update_album_tags,
            toggle_track_favorite,
            set_tracks_favorite,
            record_track_play,
            ignored_tracks::set_ignored_tracks,
            listening_stats::get_listening_stats,
            listening_stats::remove_listening_event,
            listening_time::get_listening_time_by_track,
            listening_time::save_listening_minutes,
            portable_history::export_listening_history,
            portable_history::preview_listening_history_import,
            portable_history::import_listening_history,
            portable_history::associate_listening_history_track,
            set_album_genres,
            set_album_cover,
            set_artist_genres,
            create_playlist,
            rename_playlist,
            delete_playlist,
            add_track_to_playlist,
            add_tracks_to_playlist,
            remove_track_from_playlist,
            move_playlist_track,
            read_track_lyrics,
            lyrics_edits::save_edited_lyrics,
            lyrics_edits::restore_original_lyrics,
            auto_find_track_lyrics,
            search_track_lyrics_results,
            save_track_lyrics_result,
            remove_cached_track_lyrics,
            set_track_lyrics_offset,
            detect_audio_cd,
            lookup_cd_metadata,
            lookup_cd_cover,
            inspect_cover_image,
            rip_cd_to_flac,
            play_track,
            pause_playback,
            resume_playback,
            get_playback_status,
            stage_gapless_track,
            seek_playback,
            set_playback_volume
        ])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}
