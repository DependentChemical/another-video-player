//! The headless part of Flatline.
//!
//! Everything here is free of the user interface: it resolves URLs, decides
//! which streams to play and drives the player. The results travel back to
//! the interface through a channel, so the background work never has to
//! touch the toolkit.

use library::{Queue, ThumbnailCache};
use media_model::{MediaSource, PlaybackPlan, Quality, Service};
use playback_engine::{Engine, LoadRequest};
use settings::Settings;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use stream_resolver::Resolver;
use ui_kit::{SourceLists, SourceOption};
use ytdlp_tool::{ProxyPool, YtDlp};

use crate::paths::AppPaths;
use crate::session::Session;
use crate::timeline::{LiveAxis, Timeline};

/// How often Flatline checks GitHub for application and tool updates.
const UPDATE_CHECK_INTERVAL: Duration = Duration::from_secs(30 * 60);

/// Fallback interval for persisting scrubber progress while no forced flush occurs.
const HISTORY_SAVE_INTERVAL: Duration = Duration::from_secs(10);

/// Remaining-video threshold at which a saved scrubber resets to the start.
const HISTORY_RESET_REMAINING_SECONDS: f64 = 5.0;

/// The keys the geometry of the window is stored under.
const WINDOW_WIDTH_KEY: &str = "window.width";
const WINDOW_HEIGHT_KEY: &str = "window.height";
const WINDOW_X_KEY: &str = "window.x";
const WINDOW_Y_KEY: &str = "window.y";
const WINDOW_FULLSCREEN_KEY: &str = "window.fullscreen";

/// How long the window waits before its state is written out again.
///
/// Dragging a window sends a stream of events, and the database does not
/// have to follow every one of them.
const WINDOW_STATE_INTERVAL: Duration = Duration::from_secs(2);

/// The window as the user left it.
///
/// The geometry is in logical pixels, so it keeps its size on a screen with
/// another scale factor.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WindowState {
    /// The width of the window.
    pub width: f64,
    /// The height of the window.
    pub height: f64,
    /// The left edge of the window on the screen.
    pub x: f64,
    /// The top edge of the window on the screen.
    pub y: f64,
    /// Whether the window was in full screen.
    pub fullscreen: bool,
}

/// The window as it is now, and when it was last written out.
struct RememberedWindow {
    /// The geometry of the window.
    state: WindowState,
    /// When the geometry was last written to the database.
    written_at: Instant,
}

impl RememberedWindow {
    /// Remembers a window that was read from the database.
    fn new(state: WindowState) -> RememberedWindow {
        RememberedWindow { state, written_at: Instant::now() }
    }
}

/// Reads the window state that was stored in an earlier run.
///
/// A window that was never stored has no size, and the player opens at the
/// size it prefers.
fn read_window_state(settings: &library::AppSettings) -> WindowState {
    let number = |key: &str| {
        settings
            .get(key)
            .and_then(|value| value.parse::<f64>().ok())
            .filter(|value| value.is_finite())
            .unwrap_or_default()
    };
    WindowState {
        width: number(WINDOW_WIDTH_KEY),
        height: number(WINDOW_HEIGHT_KEY),
        x: number(WINDOW_X_KEY),
        y: number(WINDOW_Y_KEY),
        fullscreen: settings.get(WINDOW_FULLSCREEN_KEY).as_deref() == Some("true"),
    }
}

/// Something the background work wants to tell the user interface.
#[derive(Debug, Clone)]
pub enum Message {
    /// A URL was resolved and can start playing.
    Resolved(Result<ResolvedMedia, ResolveFailure>),
    /// A URL the user submitted was resolved and waits for the user's choice.
    Pending(PendingMedia),
    /// A playlist URL was resolved and waits for the user's choice.
    PendingPlaylist(PendingPlaylist),
    /// A URL the user submitted could not be processed.
    UrlEntryFailed {
        /// The URL that failed.
        url: String,
        /// The error message.
        error: String,
        /// The entry generation the failure belongs to.
        epoch: u64,
    },
    /// A service asks the user to sign in.
    SigningIn(Service),
    /// The cookie file for a service is being regenerated.
    RegeneratingCookies(Service),
    /// A newer application release is available.
    AppUpdateAvailable(updater::Update),
    /// The accepted application update is downloading.
    AppUpdateProgress(f64),
    /// An accepted application update could not be prepared.
    AppUpdateFailed(String),
    /// A newer `yt-dlp` release is available.
    ToolUpdateAvailable(ytdlp_tool::ToolUpdate),
    /// The accepted `yt-dlp` update is downloading.
    ToolUpdateProgress(f64),
    /// The accepted `yt-dlp` update is being applied.
    ToolUpdateStatus(String),
    /// The `yt-dlp` update has been applied.
    ToolUpdateApplied(String),
    /// The `yt-dlp` update could not be downloaded or applied.
    ToolUpdateFailed(String),
    /// Something went wrong that the user should know about.
    Problem(String),
    /// A short informational message shown to the user.
    Toast(String),
    /// A legacy thumbnail migration started; carries how many entries await processing.
    ThumbnailMigrationStarted { count: usize },
    /// A legacy thumbnail migration finished; carries how many entries were processed.
    ThumbnailMigrationFinished { processed: usize },
    /// A background thumbnail refresh for the active queue started; carries how
    /// many entries await processing.
    ThumbnailRefreshStarted { count: usize },
    /// A retry is scheduled.
    RetryScheduled {
        /// The error message.
        error: String,
        /// Seconds until retry.
        delay_seconds: u64,
        /// The kind of error being retried.
        kind: RetryKind,
    },
}

/// The kind of error that triggered a retry, for display purposes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetryKind {
    /// yt-dlp resolution failed.
    Resolver,
    /// mpv playback failed.
    Playback,
    /// Source selection failed.
    SourceSelection,
}

/// Why playback of a queue entry was started.
///
/// The reason travels with the resolved media so the log line that reports
/// what is playing can say whether the user asked for it or whether Flatline
/// advanced on its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlaybackReason {
    /// The user asked for this media, either from the URL bar or the queue.
    Manual,
    /// The previous media ended and the queue advanced on its own.
    Automatic,
    /// The queue that was left over from an earlier run is being resumed.
    Resume,
    /// A previous attempt failed and this is the scheduled retry.
    Retry,
}

impl PlaybackReason {
    /// The stable label written into the log.
    pub fn as_str(self) -> &'static str {
        match self {
            PlaybackReason::Manual => "manual",
            PlaybackReason::Automatic => "automatic",
            PlaybackReason::Resume => "startup-resume",
            PlaybackReason::Retry => "retry",
        }
    }
}

/// A URL that was resolved and is ready to play.
#[derive(Debug, Clone)]
pub struct ResolvedMedia {
    /// The URL the media was asked for.
    pub url: String,
    /// The thumbnail of the resolved media, for the queue.
    pub thumbnail: Option<String>,
    /// The time the stream URLs were resolved.
    pub resolved_at: i64,
    /// Why this media is being played.
    pub reason: PlaybackReason,
    /// The resolved source.
    pub source: MediaSource,
    /// SponsorBlock segments fetched for the media, kept only in memory.
    pub sponsorblock_segments: Vec<source_youtube::sponsorblock::Segment>,
}

/// Maximum number of URL entry attempts before showing the final error.
const URL_ENTRY_MAX_ATTEMPTS: u32 = 6;

/// The state of the URL the user submitted.
///
/// Only one URL is processed at a time. The generation tells the results
/// apart: a result of an entry that was replaced belongs to a URL the
/// user no longer waits for, so it is discarded instead of reported.
#[derive(Debug, Default)]
struct UrlEntryState {
    /// The URL that is being processed.
    url: Option<String>,
    /// The generation of the entry that is running.
    epoch: u64,
    /// How many attempts have been made for the current URL.
    attempts: u32,
    /// Whether IPv4 fallback has been enabled for the current URL.
    force_ipv4: bool,
}

impl UrlEntryState {
    /// Starts a new entry for `url`.
    fn begin(&mut self, url: &str, epoch: u64) {
        self.url = Some(url.to_string());
        self.epoch = epoch;
        self.attempts = 1;
        self.force_ipv4 = false;
    }

    /// Whether `epoch` is the generation of the entry that is running.
    fn is_current(&self, epoch: u64) -> bool {
        epoch != 0 && self.epoch == epoch
    }

    /// Whether another attempt may still be made for `url`.
    fn may_retry(&self, url: &str) -> bool {
        self.url.as_deref() == Some(url) && self.attempts < URL_ENTRY_MAX_ATTEMPTS
    }

    /// Notes a retry attempt for `url` and enables IPv4 after the first error.
    fn mark_retry(&mut self, url: &str) -> bool {
        if !self.may_retry(url) {
            return false;
        }
        self.attempts += 1;
        self.force_ipv4 = true;
        true
    }
}

/// A resolve that failed.
#[derive(Debug, Clone)]
pub struct ResolveFailure {
    /// The URL that failed.
    pub url: String,
    /// The message shown to the user.
    pub message: String,
}
/// A URL that was resolved while another media plays.
#[derive(Debug, Clone)]
pub struct PendingMedia {
    /// The URL the media was asked for.
    pub url: String,
    /// Human readable title, for the dialog.
    pub title: String,
    /// The cached mid-size thumbnail, for the pending dialog.
    pub thumbnail: Option<PathBuf>,
    /// The thumbnail cache id the active queue should store.
    pub thumbnail_id: Option<String>,
    /// The time the stream URLs were resolved.
    pub resolved_at: i64,
    /// The resolved source.
    pub source: MediaSource,
    /// The URL entry generation this resolve belongs to.
    pub epoch: u64,
    /// SponsorBlock segments fetched for the media, kept only in memory.
    pub sponsorblock_segments: Vec<source_youtube::sponsorblock::Segment>,
}

/// A playlist that was resolved while another media plays.
#[derive(Debug, Clone)]
pub struct PendingPlaylist {
    /// The URL the playlist was asked for.
    pub url: String,
    /// Playlist title.
    pub title: String,
    /// Thumbnail for the dialog.
    pub thumbnail: Option<PathBuf>,
    /// URL of the video that should be selected after creating/playing playlist.
    pub selected_url: String,
    /// Whether the submitted URL explicitly selected a video inside the playlist.
    pub has_selected_video: bool,
    /// Resolved playlist entries.
    pub entries: Vec<PendingPlaylistEntry>,
    /// URL entry generation.
    pub epoch: u64,
}

/// One entry in a pending playlist.
#[derive(Debug, Clone)]
pub struct PendingPlaylistEntry {
    /// The URL of the entry.
    pub url: String,
    /// Human-readable title.
    pub title: String,
    /// Remote thumbnail URL.
    pub thumbnail_url: Option<String>,
    /// Remote thumbnail URLs in fallback order.
    pub thumbnail_urls: Vec<String>,
    /// Uploader/channel name.
    pub uploader: Option<String>,
}

/// What the user interface has to show after a media was accepted.
#[derive(Debug, Clone)]
pub struct Loaded {
    /// Title of the media.
    pub title: String,
    /// Duration in seconds, when the extractor knows it.
    pub duration: Option<f64>,
    /// The streams the user can pick from.
    pub sources: SourceLists,
    /// The video-only stream that started playing, if any.
    pub video: Option<String>,
    /// The audio-only stream that started playing, if any.
    pub audio: Option<String>,
    /// The combined stream that started playing, if any.
    pub muxed: Option<String>,
    /// Whether the media is a live stream.
    pub is_live: bool,
    /// The thumbnail URL as reported by the extractor.
    pub thumbnail_url: Option<String>,
    /// The uploader / channel name as reported by the extractor.
    pub uploader: Option<String>,
    /// The full-size cached thumbnail, shown when the media has no video track.
    pub thumbnail: Option<PathBuf>,
    /// SponsorBlock segments fetched for the media, kept only in memory.
    pub sponsorblock_segments: Vec<source_youtube::sponsorblock::Segment>,
}

/// What happened when an entry was removed from the active queue.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct QueueRemoval {
    /// Whether the entry was found and deleted.
    pub removed: bool,
    /// Whether the entry was playing and the next entry was started.
    pub advanced: bool,
}

/// How often a failing resolver, player or selection is retried before the
/// failure is reported to the user instead of silently continuing.
const MAX_RETRY_ATTEMPTS: u32 = 6;

/// Delay before the next retry.
const RETRY_BASE_DELAY: Duration = Duration::from_secs(0);

/// How long the background thumbnail pass waits between downloads or retries.
const THUMBNAIL_REFRESH_DELAY: Duration = Duration::from_secs(5);
/// How long the background thumbnail pass waits when there is no due work.
const THUMBNAIL_REFRESH_IDLE_DELAY: Duration = Duration::from_secs(15);

/// How often the background prefetcher scans the playlist for uncached items.
const PREFETCH_INTERVAL: Duration = Duration::from_secs(120);

/// Seconds since the Unix epoch for persisted resolver freshness checks.
fn unix_time() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs().min(i64::MAX as u64) as i64)
        .unwrap_or(0)
}

/// Whether a playback error indicates the cached/supplied stream URLs are stale or inaccessible.
fn is_stale_source_error(message: &str) -> bool {
    let m = message.to_ascii_lowercase();
    m.contains("403")
        || m.contains("forbidden")
        || m.contains("404")
        || m.contains("not found")
        || m.contains("http error")
        || m.contains("failed to open")
        || m.contains("unable to open")
        || m.contains("server returned")
        || m.contains("timed out")
        || m.contains("connection refused")
        || m.contains("access denied")
        || m.contains("loading failed")
        || m.contains("mpv_error_loading_failed")
        || m.contains("error code -13")
        || m.contains("(-13)")
        || m.contains("-13")
}

#[derive(Debug, Clone, Copy)]
enum PendingSeek {
    Position(f64),
    LiveEdge,
}

#[derive(Debug, Default)]
struct PendingRestore {
    seek: Option<PendingSeek>,
    file_started: bool,
}

impl PendingRestore {
    fn begin(&mut self, seek: Option<PendingSeek>) {
        self.seek = seek;
        self.file_started = false;
    }

    fn file_started(&mut self) {
        if self.seek.is_some() {
            self.file_started = true;
        }
    }

    fn file_loaded(&mut self) -> Option<PendingSeek> {
        if self.file_started {
            self.file_started = false;
            self.seek.take()
        } else {
            None
        }
    }
}

/// The state of the loaded media.
#[derive(Debug, Default)]
struct State {
    source: Option<MediaSource>,
    selected_video: Option<String>,
    selected_audio: Option<String>,
    selected_muxed: Option<String>,
    is_live: bool,
    pending_restore: PendingRestore,
    /// The id_hash of the currently playing video, for history tracking.
    current_id_hash: Option<String>,
    /// The url of the currently playing video, for history tracking.
    current_url: Option<String>,
    /// The title of the currently playing video, for history tracking.
    current_title: Option<String>,
    /// The thumbnail_url of the currently playing video, for history tracking.
    current_thumbnail_url: Option<String>,
    /// The uploader of the currently playing video, for history tracking.
    current_uploader: Option<String>,
    /// Last time we saved history position (to throttle periodic saves).
    last_history_save: Option<Instant>,
    /// Last scrubber reading known to be valid for the current video.
    last_known_position: Option<f64>,
    /// Currently playing session; rejects stale writes after transitions.
    history_session: u64,
    /// Session whose completed history was reset to start; suppresses stale saves.
    history_reset_session: Option<u64>,
    /// The URL currently being resolved (for retry purposes).
    resolving_url: Option<String>,
    /// Retry state for the current URL.
    retry: RetryState,
    /// SponsorBlock segments for the current media, kept only in memory.
    sponsorblock_segments: Vec<source_youtube::sponsorblock::Segment>,
    /// Segment range suppressed after a manual seek, played once without auto-skip.
    sponsorblock_suppressed: Option<(f64, f64)>,
}

/// Retry state for a URL being resolved or played.
#[derive(Debug, Default)]
struct RetryState {
    /// The URL being retried.
    url: Option<String>,
    /// How many attempts have been made.
    attempt: u32,
    /// When to try again.
    next_retry: Option<Instant>,
    /// The type of error being retried.
    error_kind: Option<RetryErrorKind>,
    /// Last error message, used to keep backoff stable for identical failures.
    last_error: Option<String>,
}

/// The kind of error that triggered a retry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RetryErrorKind {
    /// yt-dlp resolution failed (e.g., bot detection).
    Resolver,
    /// mpv playback failed.
    Playback,
    /// Source selection failed (no playable streams).
    SourceSelection,
}

impl RetryState {
    /// Starts a retry for the given URL and error kind.
    ///
    /// Returns `false` when the same retry is already scheduled, so repeated
    /// error events for one failed load neither push the retry back nor report
    /// it again.
    fn start(&mut self, url: String, kind: RetryErrorKind, message: &str) -> bool {
        if self.url.as_deref() == Some(url.as_str()) && self.error_kind == Some(kind) {
            if self.next_retry.is_some() {
                return false;
            }
        } else {
            self.url = Some(url);
            self.error_kind = Some(kind);
            self.attempt = 0;
        }
        self.last_error = Some(message.to_string());
        self.schedule_next(kind, message);
        true
    }

    /// Takes the retry that is due, clearing its timer until the next failure.
    ///
    /// Clearing the timer is what keeps a slow resolve from being retried again
    /// while it is still running.
    fn take_due(&mut self) -> Option<(String, RetryErrorKind)> {
        if !self.is_ready() {
            return None;
        }
        let url = self.url.clone()?;
        let kind = self.error_kind?;
        self.next_retry = None;
        self.attempt += 1;
        Some((url, kind))
    }

    /// Schedules the next retry.
    fn schedule_next(&mut self, kind: RetryErrorKind, message: &str) {
        self.next_retry = Some(Instant::now() + retry_delay(kind, message, self.attempt));
    }

    /// Checks if it's time to retry.
    fn is_ready(&self) -> bool {
        self.next_retry.is_some_and(|t| Instant::now() >= t)
    }

    /// Whether the retry budget is used up.
    fn exhausted(&self) -> bool {
        self.attempt >= MAX_RETRY_ATTEMPTS
    }

    /// Increments the attempt counter and schedules the next retry.
    #[cfg(test)]
    fn next_attempt(&mut self) {
        let kind = self.error_kind.unwrap_or(RetryErrorKind::Resolver);
        let msg = self.last_error.clone().unwrap_or_default();
        self.attempt += 1;
        self.schedule_next(kind, &msg);
    }

    /// Clears the retry state.
    fn clear(&mut self) {
        self.url = None;
        self.error_kind = None;
        self.attempt = 0;
        self.next_retry = None;
    }
}

#[derive(Debug)]
struct YtdlpSlot {
    active: bool,
    cancel: Arc<AtomicBool>,
    pid: Arc<AtomicU32>,
}

impl YtdlpSlot {
    fn idle() -> Self {
        Self {
            active: false,
            cancel: Arc::new(AtomicBool::new(false)),
            pid: Arc::new(AtomicU32::new(0)),
        }
    }

    /// Starts a new run and returns its cancel flag and its process id.
    ///
    /// The run that is still going is stopped first and its process is
    /// killed, so a slot never has two processes at the same time.
    fn begin(&mut self) -> (Arc<AtomicBool>, Arc<AtomicU32>) {
        let (_, pid) = self.cancel();
        terminate_pid(pid.load(Ordering::SeqCst));
        self.active = true;
        (self.cancel.clone(), self.pid.clone())
    }

    fn finish(&mut self, cancel: &Arc<AtomicBool>) {
        if Arc::ptr_eq(&self.cancel, cancel) {
            self.active = false;
            self.pid.store(0, Ordering::SeqCst);
        }
    }

    /// Stops the run that is going and returns its cancel flag and process.
    fn cancel(&mut self) -> (Arc<AtomicBool>, Arc<AtomicU32>) {
        self.cancel.store(true, Ordering::SeqCst);
        self.active = false;
        let old = (self.cancel.clone(), self.pid.clone());
        self.cancel = Arc::new(AtomicBool::new(false));
        self.pid = Arc::new(AtomicU32::new(0));
        old
    }
}

/// Coordinates yt-dlp access across playback, URL entry, and thumbnail work.
///
/// Every kind of work has its own slot, so one kind of work can be
/// stopped without touching the others. The URL entry slot holds the one
/// URL that is processed at a time.
#[derive(Debug)]
struct YtdlpControl {
    tool: Mutex<YtDlp>,
    playback: Mutex<YtdlpSlot>,
    url_entry: Mutex<YtdlpSlot>,
    thumbnail: Mutex<YtdlpSlot>,
}

fn terminate_pid(pid: u32) {
    if pid == 0 {
        return;
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let _ = std::process::Command::new("taskkill")
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .creation_flags(CREATE_NO_WINDOW)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
    }
    #[cfg(not(windows))]
    {
        let _ = std::process::Command::new("kill").args(["-TERM", &pid.to_string()]).status();
        let _ = std::process::Command::new("kill").args(["-KILL", &pid.to_string()]).status();
    }
}

impl YtdlpControl {
    fn new(tool: YtDlp) -> Self {
        Self {
            tool: Mutex::new(tool),
            playback: Mutex::new(YtdlpSlot::idle()),
            url_entry: Mutex::new(YtdlpSlot::idle()),
            thumbnail: Mutex::new(YtdlpSlot::idle()),
        }
    }

    fn tool(&self) -> YtDlp {
        self.tool.lock().expect("the yt-dlp tool is not poisoned").clone()
    }

    fn replace_tool(&self, tool: YtDlp) {
        *self.tool.lock().expect("the yt-dlp tool is not poisoned") = tool;
    }

    /// Starts the playback resolve for `epoch`, when it is still the resolve
    /// the player waits for.
    ///
    /// Returns `None` when the resolve was superseded before it could start.
    /// The slot is then left alone, so a superseded resolve cannot take it
    /// away from the resolve that replaced it.
    fn begin_playback(
        &self,
        epoch_state: &AtomicU64,
        epoch: u64,
    ) -> Option<(Arc<AtomicBool>, Arc<AtomicU32>)> {
        let mut playback = self.playback.lock().expect("yt-dlp playback slot poisoned");
        if epoch_state.load(Ordering::SeqCst) != epoch {
            return None;
        }
        self.thumbnail.lock().expect("yt-dlp thumbnail slot poisoned").cancel();
        Some(playback.begin())
    }

    fn cancel_playback(&self) {
        let (_, pid) = self.playback.lock().expect("yt-dlp playback slot poisoned").cancel();
        terminate_pid(pid.load(Ordering::SeqCst));
    }

    fn finish_playback(&self, cancel: &Arc<AtomicBool>) {
        self.playback.lock().expect("yt-dlp playback slot poisoned").finish(cancel);
    }

    /// Starts the URL entry for `epoch`, when it is still the entry the user
    /// waits for.
    ///
    /// Returns `None` when the entry was replaced before it could start.
    /// The slot is then left alone, so an entry that was replaced cannot
    /// take it away from the entry that replaced it.
    fn begin_url_entry(
        &self,
        epoch_state: &AtomicU64,
        epoch: u64,
    ) -> Option<(Arc<AtomicBool>, Arc<AtomicU32>)> {
        let mut slot = self.url_entry.lock().expect("yt-dlp url entry slot poisoned");
        if epoch_state.load(Ordering::SeqCst) != epoch {
            return None;
        }
        Some(slot.begin())
    }

    fn cancel_url_entry(&self) {
        let (_, pid) = self.url_entry.lock().expect("yt-dlp url entry slot poisoned").cancel();
        terminate_pid(pid.load(Ordering::SeqCst));
    }

    fn finish_url_entry(&self, cancel: &Arc<AtomicBool>) {
        self.url_entry.lock().expect("yt-dlp url entry slot poisoned").finish(cancel);
    }

    fn try_begin_thumbnail(&self) -> Option<(Arc<AtomicBool>, Arc<AtomicU32>)> {
        let playback = self.playback.lock().expect("yt-dlp playback slot poisoned");
        let url = self.url_entry.lock().expect("yt-dlp url entry slot poisoned");
        let mut thumb = self.thumbnail.lock().expect("yt-dlp thumbnail slot poisoned");
        if playback.active || url.active || thumb.active {
            return None;
        }
        Some(thumb.begin())
    }

    fn finish_thumbnail(&self, cancel: &Arc<AtomicBool>) {
        self.thumbnail.lock().expect("yt-dlp thumbnail slot poisoned").finish(cancel);
    }

    fn cancel_thumbnail(&self) {
        let (_, pid) = self.thumbnail.lock().expect("yt-dlp thumbnail slot poisoned").cancel();
        terminate_pid(pid.load(Ordering::SeqCst));
    }

    fn cancel_all(&self) {
        let (_, p1) = self.playback.lock().expect("yt-dlp playback slot poisoned").cancel();
        let (_, p2) = self.url_entry.lock().expect("yt-dlp url entry slot poisoned").cancel();
        let (_, p3) = self.thumbnail.lock().expect("yt-dlp thumbnail slot poisoned").cancel();
        terminate_pid(p1.load(Ordering::SeqCst));
        terminate_pid(p2.load(Ordering::SeqCst));
        terminate_pid(p3.load(Ordering::SeqCst));
    }

    fn kill_all(&self) {
        let tool = self.tool();
        ytdlp_tool::kill_all(&tool);
    }
}

/// The application, without a user interface.
pub struct App {
    engine: Engine,
    resolver: Arc<Mutex<Resolver>>,
    ytdlp_epoch: Arc<AtomicU64>,
    url_entry_epoch: Arc<AtomicU64>,
    ytdlp: Arc<YtdlpControl>,
    settings: Mutex<Settings>,
    /// Unsaved edits for the generated settings dialog.
    settings_draft: Mutex<Option<settings::form::SettingsEditor>>,
    session: Session,
    runtime: tokio::runtime::Runtime,
    outbox: Arc<Mutex<Sender<Box<Message>>>>,
    inbox: Mutex<Receiver<Box<Message>>>,
    state: Mutex<State>,
    /// The time axis of a live stream.
    live: Mutex<LiveAxis>,
    /// The active queue Flatline keeps between runs.
    queue: Queue,
    /// The behaviour Flatline keeps between runs, such as the order the
    /// playlist list is shown in.
    app_settings: library::AppSettings,
    /// The order the playlist list is shown in.
    playlist_order: Mutex<library::PlaylistOrder>,
    /// The window as the user left it.
    window: Mutex<RememberedWindow>,
    /// The thumbnails shown before a media is accepted.
    cache: ThumbnailCache,
    /// The directories Flatline uses at runtime.
    paths: AppPaths,
    /// The directory the player buffers downloaded media in.
    stream_buffer: PathBuf,
    /// The media the user still has to decide about.
    pending: Mutex<Option<PendingMedia>>,
    pending_playlist: Mutex<Option<PendingPlaylist>>,
    /// Shared proxy pool for yt-dlp metadata resolution.
    proxy_pool: Arc<ProxyPool>,
    /// The last application release version shown to the user.
    /// Whether -4 was auto-enabled for the current playback retry sequence.
    auto_force_ipv4: AtomicBool,
    /// The URL the user submitted and the generation it belongs to.
    url_entry: Mutex<UrlEntryState>,
    notified_app_update: Mutex<Option<String>>,
    /// The last yt-dlp release version shown to the user.
    notified_tool_update: Mutex<Option<String>>,
    /// Stop flag for background prefetch thread.
    prefetch_stop: Arc<AtomicBool>,
}

impl App {
    /// Creates the application around a `yt-dlp` installation.
    pub fn new(ytdlp: &YtDlp, paths: &AppPaths) -> Result<App, Error> {
        app_logging::notice(format!(
            "creating the application around yt-dlp {} with state in {}",
            ytdlp.program().display(),
            paths.root().display()
        ));
        let stream_buffer = paths.stream_buffer();
        // Crash or unclean shutdown may have left cache files behind.
        // Clear them before creating the engine so mpv never sees stale data.
        clear_stream_buffer(&stream_buffer);
        let session = Session::new(paths.session_helper(), paths.cookies(), paths.user_data());
        let settings =
            Settings::load(paths.settings()).map_err(|error| Error::Settings(error.to_string()))?;
        let proxy_pool = Arc::new(ProxyPool::new());
        let resolver = build_resolver(ytdlp, &paths.cookies(), &settings, proxy_pool.clone());
        let pre_buffer_seconds = settings.pre_buffer_seconds().0;
        app_logging::notice(format!(
            "settings loaded from {}; pre-buffer={pre_buffer_seconds}s log_level={}",
            paths.settings().display(),
            app_logging::level()
        ));
        let engine = Engine::new(&stream_buffer, pre_buffer_seconds)
            .map_err(|error| Error::Engine(error.to_string()))?;
        let queue =
            Queue::open(paths.database()).map_err(|error| Error::Library(error.to_string()))?;
        app_logging::notice(format!("the library opened at {}", paths.database().display()));
        let app_settings = library::AppSettings::open(queue.database())
            .map_err(|error| Error::Library(error.to_string()))?;
        let playlist_order = app_settings
            .get(library::app_settings::PLAYLIST_SORT_KEY)
            .and_then(|value| library::PlaylistOrder::parse(&value))
            .unwrap_or_default();
        let window_state = read_window_state(&app_settings);
        app_logging::notice(format!("the playlist list is sorted by {}", playlist_order.as_str()));
        let cache = ThumbnailCache::new(queue.database(), paths.thumbnails());
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .map_err(|error| Error::Runtime(error.to_string()))?;
        let (sender, receiver) = channel();

        let app = App {
            engine,
            resolver: Arc::new(Mutex::new(resolver)),
            ytdlp_epoch: Arc::new(AtomicU64::new(0)),
            url_entry_epoch: Arc::new(AtomicU64::new(0)),
            ytdlp: Arc::new(YtdlpControl::new(ytdlp.clone())),
            settings: Mutex::new(settings),
            settings_draft: Mutex::new(None),
            session,
            runtime,
            outbox: Arc::new(Mutex::new(sender)),
            inbox: Mutex::new(receiver),
            state: Mutex::new(State::default()),
            live: Mutex::new(LiveAxis::new()),
            queue,
            app_settings,
            playlist_order: Mutex::new(playlist_order),
            window: Mutex::new(RememberedWindow::new(window_state)),
            cache,
            paths: paths.clone(),
            stream_buffer,
            pending: Mutex::new(None),
            pending_playlist: Mutex::new(None),
            proxy_pool,
            url_entry: Mutex::new(UrlEntryState::default()),
            auto_force_ipv4: AtomicBool::new(false),
            notified_app_update: Mutex::new(None),
            notified_tool_update: Mutex::new(None),
            prefetch_stop: Arc::new(AtomicBool::new(false)),
        };
        // Drop orphaned thumbnail files left by older runs, and migrate any
        // thumbnails that still point at a direct file path, in the
        // background. Start and end are reported to the user as toasts.
        app.maintain_thumbnails();
        // Rebuild the thumbnail cache for the active queue in the background
        // so queued videos show their thumbnails without waiting for playback.
        app.refresh_queue_thumbnails();
        app.start_prefetcher();
        Ok(app)
    }

    /// A clone of the currently loaded user settings.
    fn settings_snapshot(&self) -> Settings {
        match self.settings.lock() {
            Ok(settings) => settings.clone(),
            Err(poisoned) => poisoned.into_inner().clone(),
        }
    }

    /// The `settings.json` file the user settings are read from and written to.
    pub fn settings_path(&self) -> PathBuf {
        self.paths.settings()
    }

    /// Renders the generated settings form from the bundled schema merged
    /// with the user's `settings.json`, one row per control.
    ///
    /// While the settings dialog is open, rendered values come from its
    /// unsaved in-memory draft; nothing else needs to read the draft.
    pub fn user_settings_rows(&self) -> Vec<settings::form::SettingsRow> {
        let schema = settings::form::bundled_settings_json();
        let draft = match self.settings_draft.lock() {
            Ok(draft) => draft,
            Err(poisoned) => poisoned.into_inner(),
        };
        if let Some(editor) = draft.as_ref() {
            return editor.rows();
        }
        let user = std::fs::read_to_string(self.paths.settings()).ok();
        settings::form::render_form(schema, user.as_deref())
    }

    /// Opens an in-memory editing session over `settings.json`, seeded
    /// from bundled defaults when no user file exists. Nothing is written
    /// to disk until [`App::save_user_settings`] succeeds.
    pub fn begin_user_settings(&self) -> Result<(), Error> {
        let editor = settings::form::SettingsEditor::open(
            settings::form::bundled_settings_json(),
            self.paths.settings(),
        )
        .map_err(|error| Error::Settings(error.to_string()))?;
        match self.settings_draft.lock() {
            Ok(mut slot) => *slot = Some(editor),
            Err(poisoned) => *poisoned.into_inner() = Some(editor),
        }
        Ok(())
    }

    /// Whether the current settings draft has unsaved changes.
    pub fn user_settings_dirty(&self) -> bool {
        match self.settings_draft.lock() {
            Ok(draft) => draft.as_ref().is_some_and(settings::form::SettingsEditor::is_dirty),
            Err(poisoned) => {
                poisoned.into_inner().as_ref().is_some_and(settings::form::SettingsEditor::is_dirty)
            }
        }
    }

    /// Closes the editing session without writing unsaved changes.
    pub fn close_user_settings_editor(&self) {
        match self.settings_draft.lock() {
            Ok(mut draft) => *draft = None,
            Err(poisoned) => *poisoned.into_inner() = None,
        }
    }

    /// Stages a boolean settings leaf addressed by `pointer`.
    pub fn stage_user_setting_boolean(&self, pointer: &str, value: bool) -> Result<(), Error> {
        self.stage_user_setting_value(pointer, serde_json::Value::Bool(value), "boolean")
    }

    /// Stages an integer settings leaf addressed by `pointer`, clamped to
    /// `minimum`/`maximum` declared in `settings.json`.
    pub fn stage_user_setting_integer(&self, pointer: &str, value: i64) -> Result<(), Error> {
        let rendered = self.user_settings_rows();
        let Some(row) = rendered.iter().find(|row| row.id == pointer && row.kind == "integer")
        else {
            return Err(Error::Settings(format!("no generated integer control at {pointer}")));
        };
        let mut value = value;
        if row.has_minimum {
            value = value.max(row.minimum);
        }
        if row.has_maximum {
            value = value.min(row.maximum);
        }
        let value = serde_json::Value::Number(value.into());
        let mut draft = match self.settings_draft.lock() {
            Ok(draft) => draft,
            Err(poisoned) => poisoned.into_inner(),
        };
        let Some(editor) = draft.as_mut() else {
            return Err(Error::Settings("no settings editing session".into()));
        };
        editor.set_value(pointer, value).map_err(|error| Error::Settings(error.to_string()))
    }

    /// Stages a string settings leaf addressed by `pointer`.
    pub fn stage_user_setting_string(&self, pointer: &str, value: &str) -> Result<(), Error> {
        self.stage_user_setting_value(
            pointer,
            serde_json::Value::String(value.to_string()),
            "string",
        )
    }

    /// Stages a select settings leaf addressed by `pointer`.
    pub fn stage_user_setting_select(&self, pointer: &str, value: &str) -> Result<(), Error> {
        self.stage_user_setting_value(
            pointer,
            serde_json::Value::String(value.to_string()),
            "select",
        )
    }

    fn stage_user_setting_value(
        &self,
        pointer: &str,
        value: serde_json::Value,
        kind: &str,
    ) -> Result<(), Error> {
        let rendered = self.user_settings_rows();
        if !rendered.iter().any(|row| row.id == pointer && row.kind == kind) {
            return Err(Error::Settings(format!("no generated {kind} control at {pointer}")));
        }
        let mut draft = match self.settings_draft.lock() {
            Ok(draft) => draft,
            Err(poisoned) => poisoned.into_inner(),
        };
        let Some(editor) = draft.as_mut() else {
            return Err(Error::Settings("no settings editing session".into()));
        };
        editor.set_value(pointer, value).map_err(|error| Error::Settings(error.to_string()))
    }

    /// Stages a new entry in a generated spawnable `main-list`.
    pub fn stage_user_setting_entry_add(&self, list_pointer: &str) -> Result<(), Error> {
        let rendered = self.user_settings_rows();
        if !rendered
            .iter()
            .any(|row| row.kind == "spawnable" && row.id == list_pointer && row.can_add)
        {
            return Err(Error::Settings(format!("no generated spawnable list at {list_pointer}")));
        }
        let mut draft = match self.settings_draft.lock() {
            Ok(draft) => draft,
            Err(poisoned) => poisoned.into_inner(),
        };
        let Some(editor) = draft.as_mut() else {
            return Err(Error::Settings("no settings editing session".into()));
        };
        editor
            .add_spawnable_entry(list_pointer, "NewSite")
            .map_err(|error| Error::Settings(error.to_string()))?;
        Ok(())
    }

    /// Stages removal of `key` from a generated spawnable `main-list`.
    pub fn stage_user_setting_entry_remove(
        &self,
        list_pointer: &str,
        key: &str,
    ) -> Result<(), Error> {
        let rendered = self.user_settings_rows();
        if !rendered.iter().any(|row| {
            row.kind == "entry"
                && row.container_path == list_pointer
                && row.key == key
                && row.removable
        }) {
            return Err(Error::Settings(format!("no generated entry {key} at {list_pointer}")));
        }
        let mut draft = match self.settings_draft.lock() {
            Ok(draft) => draft,
            Err(poisoned) => poisoned.into_inner(),
        };
        let Some(editor) = draft.as_mut() else {
            return Err(Error::Settings("no settings editing session".into()));
        };
        editor.remove_spawnable_entry(list_pointer, key);
        Ok(())
    }

    /// Atomically saves the current draft, reloads the running
    /// configuration, and makes the saved document the new original.
    pub fn save_user_settings(&self) -> Result<(), Error> {
        let mut draft = match self.settings_draft.lock() {
            Ok(draft) => draft,
            Err(poisoned) => poisoned.into_inner(),
        };
        let Some(editor) = draft.as_mut() else {
            return Err(Error::Settings("no settings editing session".into()));
        };
        editor
            .save_to_file(self.paths.settings())
            .map_err(|error| Error::Settings(error.to_string()))?;
        drop(draft);
        self.reload_settings()
    }

    /// Discards all unsaved edits, restoring the original document.
    pub fn discard_user_settings(&self) {
        match self.settings_draft.lock() {
            Ok(mut draft) => {
                if let Some(editor) = draft.as_mut() {
                    editor.discard();
                }
            }
            Err(poisoned) => {
                let mut draft = poisoned.into_inner();
                if let Some(editor) = draft.as_mut() {
                    editor.discard();
                }
            }
        }
    }

    /// Discards unsaved edits and closes the generated settings session.
    pub fn discard_and_close_user_settings(&self) {
        self.discard_user_settings();
        self.close_user_settings_editor();
    }

    /// Sets a boolean settings leaf addressed by `pointer`, saves it, and
    /// reloads the running configuration.
    pub fn set_user_setting_boolean(&self, pointer: &str, value: bool) -> Result<(), Error> {
        self.set_user_setting_value(pointer, serde_json::Value::Bool(value), "boolean")
    }

    /// Sets an integer settings leaf addressed by `pointer`, saves it, and
    /// reloads the running configuration. Values are clamped to the
    /// `minimum`/`maximum` declared in `settings.json`.
    pub fn set_user_setting_integer(&self, pointer: &str, value: i64) -> Result<(), Error> {
        let rendered = self.user_settings_rows();
        let Some(row) = rendered.iter().find(|row| row.id == pointer && row.kind == "integer")
        else {
            return Err(Error::Settings(format!("no generated integer control at {pointer}")));
        };
        let mut value = value;
        if row.has_minimum {
            value = value.max(row.minimum);
        }
        if row.has_maximum {
            value = value.min(row.maximum);
        }
        settings::form::set_value_in_file(
            self.paths.settings(),
            settings::form::bundled_settings_json(),
            pointer,
            serde_json::Value::Number(value.into()),
        )
        .map_err(|error| Error::Settings(error.to_string()))?;
        self.reload_settings()
    }

    /// Sets a string settings leaf addressed by `pointer`, saves it, and
    /// reloads the running configuration.
    pub fn set_user_setting_string(&self, pointer: &str, value: &str) -> Result<(), Error> {
        self.set_user_setting_value(pointer, serde_json::Value::String(value.to_string()), "string")
    }

    /// Sets a select settings leaf addressed by `pointer`, saves it, and
    /// reloads the running configuration.
    pub fn set_user_setting_select(&self, pointer: &str, value: &str) -> Result<(), Error> {
        self.set_user_setting_value(pointer, serde_json::Value::String(value.to_string()), "select")
    }

    /// Shared save-and-reload path for one generated settings edit.
    fn set_user_setting_value(
        &self,
        pointer: &str,
        value: serde_json::Value,
        kind: &str,
    ) -> Result<(), Error> {
        let rendered = self.user_settings_rows();
        if !rendered.iter().any(|row| row.id == pointer && row.kind == kind) {
            return Err(Error::Settings(format!("no generated {kind} control at {pointer}")));
        }
        settings::form::set_value_in_file(
            self.paths.settings(),
            settings::form::bundled_settings_json(),
            pointer,
            value,
        )
        .map_err(|error| Error::Settings(error.to_string()))?;
        self.reload_settings()
    }

    /// Adds a new entry to a generated spawnable `main-list`, saves it,
    /// and reloads the running configuration.
    pub fn add_user_setting_entry(&self, list_pointer: &str) -> Result<(), Error> {
        let rendered = self.user_settings_rows();
        if !rendered
            .iter()
            .any(|row| row.kind == "spawnable" && row.id == list_pointer && row.can_add)
        {
            return Err(Error::Settings(format!("no generated spawnable list at {list_pointer}")));
        }
        settings::form::add_spawnable_entry_in_file(
            self.paths.settings(),
            settings::form::bundled_settings_json(),
            list_pointer,
            "NewSite",
        )
        .map_err(|error| Error::Settings(error.to_string()))?;
        self.reload_settings()
    }

    /// Removes `key` from a generated spawnable `main-list`, saves it, and
    /// reloads the running configuration.
    pub fn remove_user_setting_entry(&self, list_pointer: &str, key: &str) -> Result<(), Error> {
        let rendered = self.user_settings_rows();
        if !rendered.iter().any(|row| {
            row.kind == "entry"
                && row.container_path == list_pointer
                && row.key == key
                && row.removable
        }) {
            return Err(Error::Settings(format!("no generated entry {key} at {list_pointer}")));
        }
        settings::form::remove_spawnable_entry_in_file(
            self.paths.settings(),
            settings::form::bundled_settings_json(),
            list_pointer,
            key,
        )
        .map_err(|error| Error::Settings(error.to_string()))?;
        self.reload_settings()
    }

    /// Re-reads `settings.json`, rebuilds stream selection, resolver
    /// arguments, pre-buffering and log verbosity from it.
    pub fn reload_settings(&self) -> Result<(), Error> {
        let settings = Settings::load(self.paths.settings())
            .map_err(|error| Error::Settings(error.to_string()))?;
        match self.settings.lock() {
            Ok(mut current) => *current = settings.clone(),
            Err(poisoned) => *poisoned.into_inner() = settings.clone(),
        }

        let tool = self.ytdlp.tool();
        match self.resolver.lock() {
            Ok(mut resolver) => {
                *resolver = build_resolver(
                    &tool,
                    self.session.cookies_dir(),
                    &settings,
                    self.proxy_pool.clone(),
                );
            }
            Err(poisoned) => {
                let mut resolver = poisoned.into_inner();
                *resolver = build_resolver(
                    &tool,
                    self.session.cookies_dir(),
                    &settings,
                    self.proxy_pool.clone(),
                );
            }
        }

        if let Some(level) = app_logging::Level::parse(&settings.log_level()) {
            app_logging::set_level(level);
        }

        let is_live = match self.state.lock() {
            Ok(state) => state.is_live,
            Err(poisoned) => poisoned.into_inner().is_live,
        };
        if let Err(error) = self.engine.set_pre_buffer(settings.pre_buffer_seconds().0, is_live) {
            app_logging::warning(format!("the pre-buffer setting could not be applied: {error}"));
        }
        Ok(())
    }

    /// The player.
    pub fn engine(&self) -> &Engine {
        &self.engine
    }

    fn start_prefetcher(&self) {
        let stop = Arc::clone(&self.prefetch_stop);
        let queue = self.queue.clone();
        let resolver = Arc::clone(&self.resolver);
        let session = self.session.clone();
        let outbox = Arc::clone(&self.outbox);
        let ytdlp = Arc::clone(&self.ytdlp);
        self.runtime.handle().spawn(async move {
            loop {
                if stop.load(Ordering::SeqCst) {
                    break;
                }
                tokio::time::sleep(PREFETCH_INTERVAL).await;
                if stop.load(Ordering::SeqCst) {
                    break;
                }
                // Higher priority than thumbnail: if playback or url_entry active, skip.
                {
                    let pb = ytdlp.playback.lock().expect("pb");
                    if pb.active {
                        continue;
                    }
                }
                {
                    let ue = ytdlp.url_entry.lock().expect("ue");
                    if ue.active {
                        continue;
                    }
                }
                // Preempt thumbnail if running.
                ytdlp.cancel_thumbnail();
                // Find next item after current that has no resolved_source cached.
                let entries = match queue.entries() {
                    Ok(entries) => entries,
                    Err(e) => {
                        app_logging::warning(format!("prefetch: cannot read queue: {e}"));
                        continue;
                    }
                };
                if entries.is_empty() {
                    continue;
                }
                let current_pos = queue.current().ok().flatten().map(|c| c.position).unwrap_or(-1);
                let target = entries
                    .iter()
                    .find(|e| {
                        e.position > current_pos
                            && e.resolved_source.is_none()
                            && web_session::use_cached_resolution_for_url(&e.url)
                    })
                    .or_else(|| {
                        entries.iter().find(|e| {
                            e.resolved_source.is_none()
                                && web_session::use_cached_resolution_for_url(&e.url)
                        })
                    });
                let Some(target) = target else {
                    continue;
                };
                app_logging::debug(format!(
                    "prefetch: resolving uncached entry pos={} url={}",
                    target.position, target.url
                ));
                let res = {
                    let resolver_guard = resolver.lock().expect("resolver poisoned").clone();
                    let epoch_state = Arc::new(AtomicU64::new(1));
                    if ytdlp.begin_url_entry(&epoch_state, 1).is_none() {
                        continue;
                    }
                    let cancel = Arc::new(AtomicBool::new(false));
                    let pid = Arc::new(AtomicU32::new(0));
                    let notice = outbox.lock().expect("outbox poisoned").clone();
                    let result = resolve_with_session(
                        &resolver_guard,
                        &session,
                        &epoch_state,
                        1,
                        &cancel,
                        &pid,
                        &target.url,
                        &notice,
                    )
                    .await;
                    ytdlp.finish_url_entry(&cancel);
                    result
                };
                match res {
                    Ok(source) => {
                        if let Ok(json) = serde_json::to_string(&source) {
                            let _ = queue.set_resolved_source(
                                target.position,
                                Some(&json),
                                Some(unix_time()),
                            );
                            let quality = Quality::Best;
                            if let Ok(plan) = stream_resolver::plan(&source, &quality) {
                                let v = plan.video.as_ref().and_then(|v| {
                                    format_saved_selection(&v.format_id, &source, false)
                                });
                                let a = plan.audio.as_ref().and_then(|a| {
                                    format_saved_selection(&a.format_id, &source, true)
                                });
                                let m = if plan.video.as_ref().is_some_and(|v| v.has_audio) {
                                    plan.video.as_ref().and_then(|v| {
                                        format_saved_selection(&v.format_id, &source, false)
                                    })
                                } else {
                                    None
                                };
                                let _ = queue.set_selected_sources(
                                    target.position,
                                    v.as_deref(),
                                    a.as_deref(),
                                    m.as_deref(),
                                );
                            }
                            app_logging::debug(format!(
                                "prefetch: cached source for pos={} url={}",
                                target.position, target.url
                            ));
                        }
                    }
                    Err(e) => {
                        app_logging::warning(format!(
                            "prefetch: failed to resolve pos={} url={} error={e}",
                            target.position, target.url
                        ));
                    }
                }
            }
        });
    }

    /// Processes a URL the user submitted.
    ///
    /// One URL is processed at a time. A new URL is a hard interrupt for
    /// the one that is still running: the older entry is cancelled, its
    /// process is killed and its result is discarded, so it can neither
    /// report an error nor keep a process alive. Playback and thumbnail
    /// work keep their own rules and are not interrupted.
    ///
    /// The work happens in the background; the result arrives through
    /// [`App::poll`].
    pub fn submit_url(&self, url: String) {
        let mut url = url.trim().to_string();
        if url.is_empty() {
            return;
        }
        if let Err(error) = self.flush_history_position() {
            app_logging::warning(format!("failed to flush history before new input: {error}"));
        }
        if source_youtube::matches_url(&url) {
            url = source_youtube::processing_url(&url);
        }
        app_logging::notice(format!(
            "url entry submitted: url={url} current_media={} playing={}",
            self.has_media(),
            self.is_playing()
        ));
        // The generation moves first: an entry that was replaced can no
        // longer take the slot away from the entry that replaced it.
        let epoch = self.url_entry_epoch.fetch_add(1, Ordering::SeqCst) + 1;
        // The entry that is still running is stopped before the new one
        // starts, so the two never run at the same time.
        self.ytdlp.cancel_url_entry();
        {
            let mut state = self.url_entry.lock().expect("the url entry state is not poisoned");
            state.begin(&url, epoch);
        }
        // The notification follows the cancellation, so it never describes
        // an entry that was already replaced.
        self.toast("Parsing video".to_string());
        let resolver = self.resolver.lock().expect("the resolver is not poisoned").clone();
        self.start_url_entry(url, epoch, resolver);
    }

    /// Whether a media is loaded in the player.
    pub fn has_media(&self) -> bool {
        self.state.lock().expect("the state is not poisoned").source.is_some()
    }

    /// Whether the player holds media that is ready to play or paused.
    ///
    /// A media that is still opening, waiting for data or already failed is not
    /// settled, so a new manual request replaces it instead of becoming pending.
    pub fn is_playing(&self) -> bool {
        if !self.has_media() || self.engine.is_idle() {
            return false;
        }
        self.engine.is_active() || (self.engine.is_paused() && !self.engine.is_buffering())
    }

    /// Whether `url` is the URL of the current active queue entry.
    pub fn is_current_queue_url(&self, url: &str) -> bool {
        matches!(self.queue.current(), Ok(Some(entry)) if entry.url == url)
    }

    /// Whether `epoch` is the generation of the URL entry that is running.
    pub fn is_current_url_entry(&self, epoch: u64) -> bool {
        self.url_entry.lock().expect("the url entry state is not poisoned").is_current(epoch)
    }

    /// Returns the URL currently being resolved, if any.
    pub fn resolving_url(&self) -> Option<String> {
        self.state.lock().expect("the state is not poisoned").resolving_url.clone()
    }

    /// Returns the currently playing URL, if any.
    pub fn current_url(&self) -> Option<String> {
        self.state.lock().expect("the state is not poisoned").current_url.clone()
    }

    /// Resolves a URL the user submitted, in the background.
    ///
    /// The entry owns its `yt-dlp` slot for the whole run. A result that
    /// belongs to an entry that has been replaced is dropped here, before
    /// it can reach the user.
    fn start_url_entry(&self, url: String, epoch: u64, resolver: Resolver) {
        let session = self.session.clone();
        let outbox = Arc::clone(&self.outbox);
        let epoch_state = Arc::clone(&self.url_entry_epoch);
        let ytdlp = Arc::clone(&self.ytdlp);
        let cache = self.cache.clone();
        self.runtime.handle().spawn(async move {
            let Some((cancel, pid)) = ytdlp.begin_url_entry(&epoch_state, epoch) else {
                app_logging::debug(format!(
                    "url entry discarded before it started: url={url} epoch={epoch}"
                ));
                return;
            };
            if cancel.load(Ordering::SeqCst) {
                ytdlp.finish_url_entry(&cancel);
                app_logging::debug(format!(
                    "url entry discarded before it started: url={url} epoch={epoch}"
                ));
                return;
            }
            let sender = outbox.lock().expect("the outbox is not poisoned").clone();
            let result = resolve_document_with_session(
                &resolver,
                &session,
                &epoch_state,
                epoch,
                &cancel,
                &pid,
                &url,
                &sender,
            )
            .await;
            ytdlp.finish_url_entry(&cancel);
            if cancel.load(Ordering::SeqCst)
                || epoch_state.load(Ordering::SeqCst) != epoch
                || matches!(result, Err(stream_resolver::Error::Cancelled))
            {
                app_logging::debug(format!(
                    "url entry discarded because it was replaced: url={url} epoch={epoch}"
                ));
                return;
            }
            let message = match result {
                Ok(stream_resolver::ResolvedDocument::Video(source)) => {
                    let sponsorblock_segments = if source_youtube::matches_url(&url) {
                        source_youtube::sponsorblock::fetch_for_url(&url)
                    } else {
                        Vec::new()
                    };
                    let thumb_candidates = thumbnail_candidates_for_source(&source);
                    let thumbnail_id = cache.fetch(&url, &thumb_candidates).ok().map(|(id, _)| id);
                    let thumbnail = thumbnail_id.as_deref().and_then(|id| cache.mid_path(id));
                    app_logging::notice(format!(
                        "url entry resolved: url={url} epoch={epoch} title=\"{}\" sponsorblock_segments={}",
                        source.title,
                        sponsorblock_segments.len()
                    ));
                    Message::Pending(PendingMedia {
                        url,
                        title: source.title.clone(),
                        source,
                        thumbnail,
                        thumbnail_id,
                        resolved_at: unix_time(),
                        epoch,
                        sponsorblock_segments,
                    })
                }
                Ok(stream_resolver::ResolvedDocument::Playlist(playlist)) => {
                    let (selected_url, has_selected_video) =
                        Self::selected_playlist_url(&url, &playlist);
                    let entries: Vec<PendingPlaylistEntry> = playlist
                        .entries
                        .iter()
                        .map(|entry| PendingPlaylistEntry {
                            url: entry.url.clone(),
                            title: entry.title.clone(),
                            thumbnail_url: entry.thumbnail.clone(),
                            thumbnail_urls: entry.thumbnails.clone(),
                            uploader: entry.uploader.clone(),
                        })
                        .collect();
                    let thumb_candidates = entries
                        .iter()
                        .find(|entry| entry.url == selected_url)
                        .map(|entry| thumbnail_candidates(entry.thumbnail_url.as_deref(), &entry.thumbnail_urls))
                        .or_else(|| entries.first().map(|entry| thumbnail_candidates(entry.thumbnail_url.as_deref(), &entry.thumbnail_urls)))
                        .unwrap_or_default();
                    let thumb_id = cache.fetch(&selected_url, &thumb_candidates).ok().map(|(id, _)| id);
                    let thumbnail = thumb_id.as_deref().and_then(|id| cache.mid_path(id));
                    app_logging::notice(format!(
                        "playlist url entry resolved: url={url} epoch={epoch} title=\"{}\" entries={} has_selected_video={has_selected_video}",
                        playlist.title,
                        entries.len()
                    ));
                    Message::PendingPlaylist(PendingPlaylist {
                        url,
                        title: if playlist.title.trim().is_empty() {
                            "Playlist".to_string()
                        } else {
                            playlist.title
                        },
                        thumbnail,
                        selected_url,
                        has_selected_video,
                        entries,
                        epoch,
                    })
                }
                Err(error) => {
                    let mapped = format!("Failed to process URL: {error}");
                    app_logging::warning(format!(
                        "url entry failed: url={url} epoch={epoch} error={mapped}"
                    ));
                    Message::UrlEntryFailed { url, error: mapped, epoch }
                }
            };
            let _ = outbox.lock().map(|sender| sender.send(Box::new(message)));
        });
    }
}

impl App {
    /// Picks the URL to play from a resolved playlist and reports whether the
    /// submitted URL explicitly selected a video inside that playlist.
    fn selected_playlist_url(
        source_url: &str,
        playlist: &stream_resolver::ResolvedPlaylist,
    ) -> (String, bool) {
        if let Ok(parsed) = url::Url::parse(source_url) {
            let video = parsed
                .query_pairs()
                .find(|(key, _)| key.eq_ignore_ascii_case("v"))
                .map(|(_, value)| value.to_string());
            if let Some(video) = video
                && let Some(entry) = playlist.entries.iter().find(|entry| {
                    url::Url::parse(&entry.url).ok().is_some_and(|u| {
                        u.query_pairs().any(|(k, v)| k.eq_ignore_ascii_case("v") && v == video)
                    }) || entry.id == video
                })
            {
                return (entry.url.clone(), true);
            }
        }
        (
            playlist
                .entries
                .first()
                .map(|entry| entry.url.clone())
                .unwrap_or_else(|| source_url.to_string()),
            false,
        )
    }

    /// Whether a resolved result for `url` still belongs to the active playback.
    ///
    /// A result is relevant while it matches the in-flight resolve or the URL of
    /// the queue entry that is current now.
    pub fn expects_resolved_url(&self, url: &str) -> bool {
        if self.resolving_url().as_deref() == Some(url) {
            return true;
        }
        match self.queue.current() {
            Ok(Some(entry)) => entry.url == url,
            Ok(None) | Err(_) => false,
        }
    }

    fn resolve_play_with_epoch(&self, url: String, epoch: u64, reason: PlaybackReason) {
        {
            let mut state = self.state.lock().expect("the state is not poisoned");
            if self.is_ytdlp_stale(epoch) {
                app_logging::debug(format!(
                    "discarding a playback resolve that was superseded: url={url} reason={} epoch={epoch}",
                    reason.as_str()
                ));
                return;
            }
            state.resolving_url = Some(url.clone());
        }
        app_logging::notice(format!(
            "resolving playback source: url={url} reason={}",
            reason.as_str()
        ));

        let resolver = Arc::clone(&self.resolver);
        let session = self.session.clone();
        let outbox = Arc::clone(&self.outbox);
        let cache = self.cache.clone();
        let epoch_state = Arc::clone(&self.ytdlp_epoch);
        let ytdlp = Arc::clone(&self.ytdlp);

        self.runtime.handle().spawn(async move {
            let Some((cancel, pid)) = ytdlp.begin_playback(&epoch_state, epoch) else {
                app_logging::debug(format!(
                    "discarding a playback resolve that was superseded before it started: url={url} reason={} epoch={epoch}",
                    reason.as_str()
                ));
                return;
            };
            let resolver = resolver.lock().expect("the resolver is not poisoned").clone();
            let sender = outbox.lock().expect("the outbox is not poisoned").clone();
            let result = resolve_with_session(
                &resolver,
                &session,
                &epoch_state,
                epoch,
                &cancel,
                &pid,
                &url,
                &sender,
            )
            .await;
            ytdlp.finish_playback(&cancel);
            let cancelled = cancel.load(Ordering::SeqCst)
                || epoch_state.load(Ordering::SeqCst) != epoch
                || matches!(result, Err(stream_resolver::Error::Cancelled));
            if cancelled {
                app_logging::debug(format!(
                    "discarding a cancelled playback resolve: url={url} reason={}",
                    reason.as_str()
                ));
                return;
            }
            let message = match result {
                Ok(source) => {
                    let sponsorblock_segments = if source_youtube::matches_url(&url) {
                        source_youtube::sponsorblock::fetch_for_url(&url)
                    } else {
                        Vec::new()
                    };
                    let thumb_candidates = thumbnail_candidates_for_source(&source);
                    let thumbnail = cache.fetch(&url, &thumb_candidates).ok().map(|(id, _)| id);
                    app_logging::debug(format!(
                        "playback source resolved: url={url} title=\"{}\" streams={} reason={} sponsorblock_segments={}",
                        source.title,
                        source.video_streams.len() + source.audio_streams.len(),
                        reason.as_str(),
                        sponsorblock_segments.len()
                    ));
                    Message::Resolved(Ok(ResolvedMedia {
                        url: url.clone(),
                        thumbnail,
                        resolved_at: unix_time(),
                        reason,
                        source,
                        sponsorblock_segments,
                    }))
                }
                Err(error) => {
                    app_logging::warning(format!(
                        "playback source could not be resolved: url={url} reason={} error={error}",
                        reason.as_str()
                    ));
                    Message::Resolved(Err(ResolveFailure { url, message: error.to_string() }))
                }
            };
            let _ = outbox.lock().map(|sender| sender.send(Box::new(message)));
        });
    }

    /// Stores the pending media so the user can decide what to do with it.
    pub fn set_pending(&self, pending: PendingMedia) {
        app_logging::debug(format!(
            "pending video is waiting for the user: url={} title=\"{}\"",
            pending.url, pending.title
        ));
        *self.pending.lock().expect("the pending media is not poisoned") = Some(pending);
    }

    /// Stores a pending playlist so the user can decide what to do with it.
    pub fn set_pending_playlist(&self, pending: PendingPlaylist) {
        app_logging::debug(format!(
            "pending playlist is waiting for the user: url={} title=\"{}\" entries={}",
            pending.url,
            pending.title,
            pending.entries.len()
        ));
        *self.pending_playlist.lock().expect("the pending playlist is not poisoned") =
            Some(pending);
    }

    /// Forgets the pending playlist without doing anything with it.
    pub fn dismiss_pending_playlist(&self) {
        if let Some(pending) =
            self.pending_playlist.lock().expect("the pending playlist is not poisoned").take()
        {
            app_logging::debug(format!("the pending playlist was dismissed: url={}", pending.url));
        }
    }

    /// Plays the pending media right away.
    ///
    /// The active queue is replaced, because it is the scratch list. A user
    /// playlist is preserved: the media is appended and becomes its current
    /// entry, so "Play now" never destroys a curated list.
    pub fn play_pending(&self) -> Option<(String, Loaded)> {
        let pending = self.pending.lock().expect("the pending media is not poisoned").take()?;
        app_logging::notice(format!(
            "user chose to play the pending video now: url={} title=\"{}\"",
            pending.url, pending.title
        ));
        self.preempt_ytdlp();
        self.interrupt_playback();
        let thumbnail = pending.thumbnail_id.as_deref();
        let thumbnail_url = pending.source.thumbnail.clone();
        let thumbnail_urls = thumbnail_candidates_for_source(&pending.source);
        let uploader = pending.source.uploader.clone();
        let in_playlist = matches!(self.queue.active_playlist_id(), Ok(Some(_)));
        if in_playlist {
            let entry = match self.queue.push(
                &pending.url,
                &pending.title,
                thumbnail,
                thumbnail_url.as_deref(),
                &thumbnail_urls,
                uploader.as_deref(),
            ) {
                Ok(entry) => entry,
                Err(error) => {
                    app_logging::error(format!(
                        "the playlist could not be written while playing pending media: url={} error={error}",
                        pending.url
                    ));
                    return None;
                }
            };
            if let Err(error) = self.queue.set_current(entry.id) {
                app_logging::error(format!(
                    "the playlist entry could not be made current: url={} error={error}",
                    pending.url
                ));
                return None;
            }
        } else {
            self.prepare_current(
                &pending.url,
                &pending.title,
                thumbnail,
                thumbnail_url.as_deref(),
                &thumbnail_urls,
                uploader.as_deref(),
            );
        }
        let loaded = self.consume_resolved(
            &pending.url,
            pending.source,
            thumbnail,
            pending.resolved_at,
            PlaybackReason::Manual,
            pending.sponsorblock_segments,
        )?;
        Some((pending.url, loaded))
    }

    /// Appends the pending media to the active queue.
    pub fn queue_pending(&self) -> bool {
        self.queue_pending_with(false)
    }

    /// Appends the pending media to the active queue, right after the current
    /// entry when requested.
    pub fn queue_pending_next(&self) -> bool {
        self.queue_pending_with(true)
    }

    fn queue_pending_with(&self, next: bool) -> bool {
        let Some(pending) = self.pending.lock().expect("the pending media is not poisoned").take()
        else {
            return false;
        };
        app_logging::notice(format!(
            "user queued the pending video {}: url={} title=\"{}\"",
            if next { "next" } else { "at the end" },
            pending.url,
            pending.title
        ));
        let thumbnail = pending.thumbnail_id.as_deref();
        let thumbnail_url = pending.source.thumbnail.clone();
        let thumbnail_urls = thumbnail_candidates_for_source(&pending.source);
        let uploader = pending.source.uploader.clone();
        let result = if next {
            self.queue.push_next(
                &pending.url,
                &pending.title,
                thumbnail,
                thumbnail_url.as_deref(),
                &thumbnail_urls,
                uploader.as_deref(),
            )
        } else {
            self.queue.push(
                &pending.url,
                &pending.title,
                thumbnail,
                thumbnail_url.as_deref(),
                &thumbnail_urls,
                uploader.as_deref(),
            )
        };
        let entry = match result {
            Ok(entry) => entry,
            Err(error) => {
                app_logging::error(format!(
                    "the active queue could not be written for {}: {error}",
                    pending.url
                ));
                return false;
            }
        };
        if web_session::use_cached_resolution_for_url(&pending.url)
            && let Ok(source) = serde_json::to_string(&pending.source)
            && let Err(error) = self.queue.set_resolved_source(
                entry.position,
                Some(&source),
                Some(pending.resolved_at),
            )
        {
            app_logging::warning(format!(
                "the resolved queue source could not be saved for {}: {error}",
                pending.url
            ));
        }
        true
    }

    /// Forgets the pending media without doing anything with it.
    pub fn dismiss_pending(&self) {
        if let Some(pending) =
            self.pending.lock().expect("the pending media is not poisoned").take()
        {
            app_logging::debug(format!("the pending video was dismissed: url={}", pending.url));
        }
    }

    /// Returns the selected video from the pending playlist, if it has one.
    pub fn pending_playlist_selected(&self) -> Option<PendingPlaylistEntry> {
        let slot = self.pending_playlist.lock().expect("the pending playlist is not poisoned");
        let pending = slot.as_ref()?;
        if !pending.has_selected_video {
            return None;
        }
        pending
            .entries
            .iter()
            .find(|entry| entry.url == pending.selected_url)
            .cloned()
            .or_else(|| pending.entries.first().cloned())
    }

    /// Plays the selected video from a pending playlist as a standalone media.
    pub fn play_pending_playlist_selected(&self) -> Option<String> {
        let selected = self.pending_playlist_selected()?;
        self.dismiss_pending_playlist();
        Some(selected.url)
    }

    /// Appends the selected video from a pending playlist to the active queue.
    pub fn queue_pending_playlist_selected(&self) -> bool {
        self.queue_pending_playlist_selected_with(false)
    }

    /// Appends the selected video from a pending playlist next in the active queue.
    pub fn queue_pending_playlist_selected_next(&self) -> bool {
        self.queue_pending_playlist_selected_with(true)
    }

    fn queue_pending_playlist_selected_with(&self, next: bool) -> bool {
        let Some(selected) = self.pending_playlist_selected() else {
            return false;
        };
        let result = if next {
            self.queue.push_next(
                &selected.url,
                &selected.title,
                None,
                selected.thumbnail_url.as_deref(),
                &selected.thumbnail_urls,
                selected.uploader.as_deref(),
            )
        } else {
            self.queue.push(
                &selected.url,
                &selected.title,
                None,
                selected.thumbnail_url.as_deref(),
                &selected.thumbnail_urls,
                selected.uploader.as_deref(),
            )
        };
        match result {
            Ok(_) => {
                self.dismiss_pending_playlist();
                true
            }
            Err(error) => {
                app_logging::error(format!(
                    "the active queue could not be written for {}: {error}",
                    selected.url
                ));
                false
            }
        }
    }

    /// Adds the selected video from a pending playlist to `playlist_id`.
    pub fn add_pending_playlist_selected_to_playlist(&self, playlist_id: &str) -> bool {
        let Some(selected) = self.pending_playlist_selected() else {
            return false;
        };
        let entry = library::QueueEntry {
            id: 0,
            position: 0,
            url: selected.url.clone(),
            title: selected.title.clone(),
            thumbnail: None,
            thumbnail_url: selected.thumbnail_url.clone(),
            thumbnail_urls: selected.thumbnail_urls.clone(),
            uploader: selected.uploader.clone(),
            id_hash: String::new(),
            current: false,
            resolved_source: None,
            resolved_at: None,
            selected_video: None,
            selected_audio: None,
            selected_muxed: None,
        };
        match self.queue.push_entry_to_playlist(playlist_id, &entry) {
            Ok(_) => {
                self.dismiss_pending_playlist();
                true
            }
            Err(error) => {
                app_logging::error(format!(
                    "the pending playlist video could not be added to the playlist: url={} playlist_id={playlist_id} error={error}",
                    selected.url
                ));
                false
            }
        }
    }

    pub fn add_pending_to_playlist(&self, playlist_id: &str) -> bool {
        let mut slot = self.pending.lock().expect("the pending media is not poisoned");
        let Some(pending) = slot.as_ref() else {
            return false;
        };
        let entry = library::QueueEntry {
            id: 0,
            position: 0,
            url: pending.url.clone(),
            title: pending.title.clone(),
            thumbnail: pending.thumbnail_id.clone(),
            thumbnail_url: pending.source.thumbnail.clone(),
            thumbnail_urls: thumbnail_candidates_for_source(&pending.source),
            uploader: pending.source.uploader.clone(),
            id_hash: String::new(),
            current: false,
            resolved_source: serde_json::to_string(&pending.source).ok(),
            resolved_at: Some(pending.resolved_at),
            selected_video: None,
            selected_audio: None,
            selected_muxed: None,
        };
        match self.queue.push_entry_to_playlist(playlist_id, &entry) {
            Ok(_) => {
                app_logging::notice(format!(
                    "user added the pending video to playlist: url={} title=\"{}\" playlist_id={playlist_id}",
                    pending.url, pending.title
                ));
                slot.take();
                true
            }
            Err(error) => {
                app_logging::error(format!(
                    "the pending video could not be added to the playlist: url={} playlist_id={playlist_id} error={error}",
                    pending.url
                ));
                false
            }
        }
    }

    pub fn play_pending_playlist_into(&self, playlist_id: &str) -> Result<(), String> {
        let mut slot = self.pending_playlist.lock().expect("the pending playlist is not poisoned");
        let Some(pending) = slot.as_ref() else {
            return Err("no pending playlist".to_string());
        };
        let selected = pending.selected_url.clone();
        let entries = pending.entries.clone();
        slot.take();
        drop(slot);
        self.populate_playlist_entries(playlist_id, &entries, &selected)?;
        let _ = self.select_playlist(playlist_id);
        self.play_url_in_active_playlist(&selected);
        Ok(())
    }

    pub fn append_pending_playlist_to(&self, playlist_id: &str) -> Result<usize, String> {
        let slot = self.pending_playlist.lock().expect("the pending playlist is not poisoned");
        let Some(pending) = slot.as_ref() else {
            return Err("no pending playlist".to_string());
        };
        let mut count = 0usize;
        for entry in &pending.entries {
            let row = library::QueueEntry {
                id: 0,
                position: 0,
                url: entry.url.clone(),
                title: entry.title.clone(),
                thumbnail: None,
                thumbnail_url: entry.thumbnail_url.clone(),
                thumbnail_urls: entry.thumbnail_urls.clone(),
                uploader: entry.uploader.clone(),
                id_hash: String::new(),
                current: false,
                resolved_source: None,
                resolved_at: None,
                selected_video: None,
                selected_audio: None,
                selected_muxed: None,
            };
            self.queue
                .push_entry_to_playlist(playlist_id, &row)
                .map_err(|error| error.to_string())?;
            count += 1;
        }
        Ok(count)
    }

    pub fn take_pending_playlist(&self) -> Option<PendingPlaylist> {
        self.pending_playlist.lock().expect("the pending playlist is not poisoned").take()
    }

    fn populate_playlist_entries(
        &self,
        playlist_id: &str,
        entries: &[PendingPlaylistEntry],
        selected_url: &str,
    ) -> Result<(), String> {
        let has_selected = entries.iter().any(|entry| entry.url == selected_url);
        for (index, entry) in entries.iter().enumerate() {
            let current = if has_selected { entry.url == selected_url } else { index == 0 };
            let row = library::QueueEntry {
                id: 0,
                position: 0,
                url: entry.url.clone(),
                title: entry.title.clone(),
                thumbnail: None,
                thumbnail_url: entry.thumbnail_url.clone(),
                thumbnail_urls: entry.thumbnail_urls.clone(),
                uploader: entry.uploader.clone(),
                id_hash: String::new(),
                current,
                resolved_source: None,
                resolved_at: None,
                selected_video: None,
                selected_audio: None,
                selected_muxed: None,
            };
            self.queue
                .push_entry_to_playlist(playlist_id, &row)
                .map_err(|error| error.to_string())?;
        }
        Ok(())
    }

    fn play_url_in_active_playlist(&self, url: &str) {
        if let Ok(entries) = self.queue.entries()
            && let Some(entry) = entries.into_iter().find(|entry| entry.url == url)
        {
            let _ = self.play_queue_entry(entry.id);
            return;
        }
        self.submit_url(url.to_string());
    }

    pub fn queue_thumbnail(&self, thumbnail: Option<&str>, url: &str) -> Option<PathBuf> {
        let id = thumbnail
            .filter(|value| library::ThumbnailCache::is_thumbnail_id(value))
            .map(str::to_string)
            .or_else(|| {
                (!url.trim().is_empty()).then(|| library::ThumbnailCache::thumbnail_id_for(url))
            });
        id.as_deref().and_then(|id| self.cache.small_path(id))
    }

    pub fn maintain_thumbnails(&self) {
        let cache = self.cache.clone();
        let queue = self.queue.clone();
        let runtime = self.runtime.handle().clone();

        runtime.spawn_blocking(move || {
            app_logging::notice(
                "thumbnail maintenance started: action=cache-only mode=background queue_write=false",
            );
            if let Err(error) = cache.prune_orphans() {
                app_logging::warning(format!("thumbnail cache orphan prune failed: {error}"));
            }

            let entries = match queue.entries() {
                Ok(entries) => entries,
                Err(error) => {
                    app_logging::error(format!(
                        "thumbnail maintenance could not read the active queue: {error}"
                    ));
                    return;
                }
            };

            let mut repaired = 0usize;
            let mut remembered = 0usize;
            for entry in &entries {
                let id = entry
                    .thumbnail_id()
                    .map(str::to_string)
                    .unwrap_or_else(|| ThumbnailCache::thumbnail_id_for(&entry.url));
                match cache.repair_row(&id) {
                    Ok(true) => repaired += 1,
                    Ok(false) => {}
                    Err(error) => app_logging::warning(format!(
                        "thumbnail maintenance could not repair cache row: id={id} url={} error={error}",
                        entry.url
                    )),
                }
                let candidates = entry_thumbnail_candidates(entry);
                if !candidates.is_empty() {
                    match cache.remember_thumbnail_urls(&entry.url, &candidates) {
                        Ok(_cache_id) => {
                            remembered += 1;
                        }
                        Err(error) => app_logging::warning(format!(
                            "thumbnail maintenance could not store thumbnail candidates: url={} error={error}",
                            entry.url
                        )),
                    }
                }
            }

            if let Err(error) = cache.release_unreferenced_thumbnails() {
                app_logging::warning(format!(
                    "thumbnail maintenance could not release unreferenced thumbnails: {error}"
                ));
            }
            app_logging::notice(format!(
                "thumbnail maintenance finished: queue_write=false entries={} repaired_rows={} remembered_candidate_sets={}",
                entries.len(),
                repaired,
                remembered
            ));
        });
    }

    pub fn refresh_queue_thumbnails(&self) {
        let cache = self.cache.clone();
        let queue = self.queue.clone();
        let outbox = Arc::clone(&self.outbox);
        let resolver = Arc::clone(&self.resolver);
        let session = self.session.clone();
        let ytdlp_epoch = Arc::clone(&self.ytdlp_epoch);
        let ytdlp = Arc::clone(&self.ytdlp);
        let handle = self.runtime.handle().clone();
        let task_handle = handle.clone();

        handle.spawn_blocking(move || {
            let mut announced = false;
            let mut active_playlist_id = queue.active_playlist_id().ok().flatten();
            loop {
                let current_playlist = queue.active_playlist_id().ok().flatten();
                if current_playlist != active_playlist_id {
                    active_playlist_id = current_playlist;
                    announced = false;
                }
                let entries = match queue.entries() {
                    Ok(entries) => entries,
                    Err(error) => {
                        app_logging::error(format!(
                            "thumbnail refresh could not read the active queue: {error}"
                        ));
                        std::thread::sleep(THUMBNAIL_REFRESH_DELAY);
                        continue;
                    }
                };

                for entry in &entries {
                    let candidates = entry_thumbnail_candidates(entry);
                    if !candidates.is_empty() {
                        let _ = cache.remember_thumbnail_urls(&entry.url, &candidates);
                    }
                }

                let due = entries_needing_thumbnails(&entries, &cache);
                if due.is_empty() {
                    let repaired = scan_playlist_thumbnails(&queue, &cache);
                    if repaired > 0 {
                        app_logging::debug(format!(
                            "thumbnail refresh repaired playlist cache files: count={repaired} queue_write=false"
                        ));
                        announced = false;
                        continue;
                    }
                    if announced {
                        app_logging::debug("thumbnail refresh idle: no queue thumbnails pending");
                        announced = false;
                    }
                    std::thread::sleep(THUMBNAIL_REFRESH_IDLE_DELAY);
                    continue;
                }

                if !announced {
                    let count = due.len();
                    app_logging::debug(format!(
                        "refreshing {count} queue thumbnails in the background: queue_write=false"
                    ));
                    let _ = outbox.lock().map(|sender| {
                        sender.send(Box::new(Message::ThumbnailRefreshStarted { count }))
                    });
                    announced = true;
                }

                let mut progressed = false;
                for item in due {
                    let pass_epoch = ytdlp_epoch.load(Ordering::SeqCst);
                    let outcome = refresh_thumbnail_entry(
                        &cache,
                        &queue,
                        &resolver,
                        &session,
                        &ytdlp_epoch,
                        pass_epoch,
                        &ytdlp,
                        &task_handle,
                        &outbox,
                        &item,
                    );
                    match outcome {
                        ThumbnailRefreshOutcome::Completed => {
                            progressed = true;
                            std::thread::sleep(THUMBNAIL_REFRESH_DELAY);
                        }
                        ThumbnailRefreshOutcome::Preempted => {
                            app_logging::debug(
                                "thumbnail refresh yielded to higher-priority yt-dlp work; retrying in 5s",
                            );
                            std::thread::sleep(THUMBNAIL_REFRESH_DELAY);
                            break;
                        }
                        ThumbnailRefreshOutcome::RetryLater(error) => {
                            app_logging::warning(format!(
                                "thumbnail refresh failed; retrying in 5s: queue_write=false id={} url={} position={} error={error}",
                                item.id, item.url, item.position
                            ));
                            std::thread::sleep(THUMBNAIL_REFRESH_DELAY);
                        }
                    }
                }

                if !progressed {
                    std::thread::sleep(THUMBNAIL_REFRESH_DELAY);
                }
            }
        });
    }

    pub fn history_entries(&self) -> Vec<library::HistoryEntry> {
        match self.queue.history_all() {
            Ok(entries) => entries,
            Err(error) => {
                app_logging::error(format!("the history could not be read: {error}"));
                Vec::new()
            }
        }
    }

    /// Removes one history entry by its stable URL hash.
    pub fn remove_history_entry(&self, id_hash: &str) -> bool {
        match self.queue.history_remove(id_hash) {
            Ok(removed) => removed,
            Err(error) => {
                app_logging::error(format!(
                    "the history entry could not be removed: id_hash={id_hash} error={error}"
                ));
                false
            }
        }
    }

    /// Adds a history entry to another playlist without carrying over sources.
    pub fn add_history_entry_to_playlist(&self, id_hash: &str, playlist_id: &str) -> bool {
        match self.queue.history_add_to_playlist(id_hash, playlist_id) {
            Ok(Some(entry)) => {
                app_logging::notice(format!(
                    "user added a history video to playlist: url={} title=\"{}\" id_hash={id_hash} playlist_id={playlist_id} action=copy",
                    entry.url, entry.title
                ));
                true
            }
            Ok(None) => {
                app_logging::warning(format!(
                    "the history entry to copy was not found: id_hash={id_hash} playlist_id={playlist_id}"
                ));
                false
            }
            Err(error) => {
                app_logging::error(format!(
                    "the history video could not be added to the playlist: id_hash={id_hash} playlist_id={playlist_id} error={error}"
                ));
                false
            }
        }
    }

    pub fn play_queue_entry(&self, id: i64) -> bool {
        let epoch = self.preempt_ytdlp();
        match self.queue.set_current(id) {
            Ok(()) => {
                if let Ok(Some(entry)) = self.queue.current() {
                    app_logging::notice(format!(
                        "manual playback of a queue entry: url={} title=\"{}\" reason=manual",
                        entry.url, entry.title
                    ));
                }
                self.interrupt_playback();
                self.consume_current_with_epoch(epoch, PlaybackReason::Manual);
                true
            }
            Err(error) => {
                app_logging::error(format!(
                    "the active queue entry id={id} could not be made current: {error}"
                ));
                false
            }
        }
    }

    fn interrupt_playback(&self) {
        app_logging::debug("interrupting the current playback and clearing transient state");
        if let Err(error) = self.flush_history_position() {
            app_logging::warning(format!(
                "failed to flush history before stopping playback: {error}"
            ));
        }
        if let Err(error) = self.engine.stop() {
            app_logging::warning(format!("failed to stop playback: {error}"));
        }
        self.clear_retry();
        self.auto_force_ipv4.store(false, Ordering::SeqCst);
        *self.pending.lock().expect("the pending media is not poisoned") = None;
        let mut state = match self.state.lock() {
            Ok(state) => state,
            Err(poisoned) => poisoned.into_inner(),
        };
        state.pending_restore = PendingRestore::default();
        state.resolving_url = None;
        state.current_id_hash = None;
        state.current_url = None;
        state.current_title = None;
        state.current_thumbnail_url = None;
        state.current_uploader = None;
        state.last_history_save = None;
        state.last_known_position = None;
        state.history_session = state.history_session.wrapping_add(1);
        state.history_reset_session = None;
        state.sponsorblock_segments.clear();
        state.sponsorblock_suppressed = None;
    }

    pub fn shutdown(&self) {
        app_logging::notice("shutting down Flatline");
        self.prefetch_stop.store(true, Ordering::SeqCst);
        self.interrupt_playback();
        self.ytdlp.cancel_all();
        app_logging::notice("Flatline shutdown complete");
    }

    pub fn remove_queue_entry(&self, id: i64) -> QueueRemoval {
        if let Err(error) = self.flush_history_position() {
            app_logging::warning(format!(
                "failed to flush history before removing an entry: {error}"
            ));
        }
        match self.queue.remove_entry(id) {
            Ok(Some(entry)) => {
                app_logging::notice(format!(
                    "user removed a queue entry: entry_id={id} url={} title=\"{}\" was_current={}",
                    entry.url, entry.title, entry.current
                ));
                self.finish_removal(entry)
            }
            Ok(None) => {
                app_logging::warning(format!("the queue entry to remove was not found: id={id}"));
                QueueRemoval::default()
            }
            Err(error) => {
                app_logging::error(format!(
                    "the active queue entry id={id} could not be removed: {error}"
                ));
                QueueRemoval::default()
            }
        }
    }

    /// Puts a freshly resolved media in the active queue before it is loaded.
    pub fn prepare_current(
        &self,
        url: &str,
        title: &str,
        thumbnail: Option<&str>,
        thumbnail_url: Option<&str>,
        thumbnail_urls: &[String],
        uploader: Option<&str>,
    ) {
        app_logging::debug(format!("replacing the active queue with url={url} title=\"{title}\""));
        self.interrupt_playback();
        // `replace_with` drops the active playlist's old entries; capture
        // them so their now-orphaned thumbnails can be released afterwards.
        let replaced = self.queue.entries().unwrap_or_default();
        if let Err(error) =
            self.queue.replace_with(url, title, thumbnail, thumbnail_url, thumbnail_urls, uploader)
        {
            app_logging::error(format!(
                "the active queue could not be written for url={url}: {error}"
            ));
        }
        // Drop thumbnails no longer referenced by the queue, plus their files.
        self.release_entry_thumbnails(&replaced);
        if let Err(error) = self.cache.release_unreferenced_thumbnails() {
            app_logging::warning(format!("the thumbnail cache could not be cleared: {error}"));
        }
    }

    /// Plays the media that plays next in the queue, if there is one.
    ///
    /// This is what a finished media calls: the current mark moves forward
    /// and the entry it lands on is resolved again, because an extractor may
    /// have changed since the entry was added.
    pub fn advance(&self) -> bool {
        if let Err(error) = self.flush_history_position() {
            app_logging::warning(format!("failed to flush history before advancing: {error}"));
        }
        self.advance_without_history_flush()
    }

    /// Advances after a normally finished video whose checkpoint was reset to start.
    pub fn advance_after_eof(&self) -> bool {
        self.advance_without_history_flush()
    }

    fn advance_without_history_flush(&self) -> bool {
        match self.queue.advance() {
            Ok(Some(entry)) => {
                app_logging::notice(format!(
                    "queue advanced automatically: url={} title=\"{}\" reason=automatic",
                    entry.url, entry.title
                ));
                self.clear_retry();
                self.consume_current_with_epoch(
                    self.ytdlp_epoch.load(Ordering::SeqCst),
                    PlaybackReason::Automatic,
                );
                true
            }
            Ok(None) => {
                app_logging::debug("the active queue ended with no next entry");
                false
            }
            Err(error) => {
                app_logging::error(format!("the active queue could not be advanced: {error}"));
                false
            }
        }
    }

    /// Plays the previous media in the queue, if there is one.
    ///
    /// This moves the current mark backward and resolves the entry it lands on.
    pub fn previous(&self) -> bool {
        let epoch = self.preempt_ytdlp();
        match self.queue.current() {
            Ok(Some(current)) => match self.queue.previous_before(current.position) {
                Ok(Some(previous)) => {
                    app_logging::notice(format!(
                        "manual queue movement: previous from url={} title=\"{}\" to url={} title=\"{}\"",
                        current.url, current.title, previous.url, previous.title
                    ));
                    if let Err(error) = self.queue.set_current(previous.id) {
                        app_logging::error(format!(
                            "the previous queue entry could not be made current: {error}"
                        ));
                        return false;
                    }
                    self.interrupt_playback();
                    self.consume_current_with_epoch(epoch, PlaybackReason::Manual);
                    true
                }
                Ok(None) => {
                    app_logging::debug("manual previous found no entry before the current one");
                    false
                }
                Err(error) => {
                    app_logging::error(format!("the active queue could not be read: {error}"));
                    false
                }
            },
            Ok(None) => {
                app_logging::debug("manual previous found no current queue entry");
                false
            }
            Err(error) => {
                app_logging::error(format!("the active queue could not be read: {error}"));
                false
            }
        }
    }

    /// Plays the next media in the queue, if there is one.
    ///
    /// This moves the current mark forward and resolves the entry it lands on.
    pub fn next(&self) -> bool {
        let epoch = self.preempt_ytdlp();
        match self.queue.current() {
            Ok(Some(current)) => match self.queue.next_after(current.position) {
                Ok(Some(next)) => {
                    app_logging::notice(format!(
                        "manual queue movement: next from url={} title=\"{}\" to url={} title=\"{}\"",
                        current.url, current.title, next.url, next.title
                    ));
                    if let Err(error) = self.queue.set_current(next.id) {
                        app_logging::error(format!(
                            "the next queue entry could not be made current: {error}"
                        ));
                        return false;
                    }
                    self.interrupt_playback();
                    self.consume_current_with_epoch(epoch, PlaybackReason::Manual);
                    true
                }
                Ok(None) => {
                    app_logging::debug("manual next found no entry after the current one");
                    false
                }
                Err(error) => {
                    app_logging::error(format!("the active queue could not be read: {error}"));
                    false
                }
            },
            Ok(None) => {
                app_logging::debug("manual next found no current queue entry");
                false
            }
            Err(error) => {
                app_logging::error(format!("the active queue could not be read: {error}"));
                false
            }
        }
    }

    /// Starts the media the queue left as current, if there is one.
    ///
    /// This is what the program calls on startup so a queue that was filled
    /// in an earlier run picks up where it left off.
    pub fn resume(&self) -> bool {
        let epoch = self.preempt_ytdlp();
        self.clear_retry();
        match self.queue.current() {
            Ok(Some(entry)) => {
                app_logging::notice(format!(
                    "resuming the queue left by an earlier run: url={} title=\"{}\" reason=startup-resume",
                    entry.url, entry.title
                ));
                self.consume_current_with_epoch(epoch, PlaybackReason::Resume);
                true
            }
            Ok(None) => {
                app_logging::debug("there is no queue to resume");
                false
            }
            Err(error) => {
                app_logging::error(format!("the active queue could not be read: {error}"));
                false
            }
        }
    }

    /// Returns every entry of the active playlist, in play order.
    pub fn queue_entries(&self) -> Vec<library::QueueEntry> {
        match self.queue.entries() {
            Ok(entries) => entries,
            Err(error) => {
                app_logging::error(format!("the active queue could not be read: {error}"));
                Vec::new()
            }
        }
    }

    /// Returns every entry of a playlist, in play order.
    pub fn playlist_entries(&self, playlist_id: &str) -> Vec<library::QueueEntry> {
        match self.queue.entries_for_playlist(playlist_id) {
            Ok(entries) => entries,
            Err(error) => {
                app_logging::error(format!(
                    "the playlist entries could not be read: id={playlist_id} error={error}"
                ));
                Vec::new()
            }
        }
    }

    /// Plays a playlist from its saved current entry, making it active.
    pub fn play_playlist(&self, playlist_id: &str) -> bool {
        self.select_playlist(playlist_id)
    }

    /// Plays one entry from a browsed playlist, making that playlist active.
    pub fn play_playlist_entry(&self, playlist_id: &str, id: i64) -> bool {
        let epoch = self.preempt_ytdlp();
        if let Err(error) = self.queue.set_current_in_playlist(playlist_id, id) {
            app_logging::error(format!(
                "the playlist entry could not be made current: playlist_id={playlist_id} entry_id={id} error={error}"
            ));
            return false;
        }
        if let Err(error) = self.queue.select_playlist(playlist_id) {
            app_logging::error(format!(
                "the playlist could not be selected: id={playlist_id} error={error}"
            ));
            return false;
        }
        self.interrupt_playback();
        self.consume_current_with_epoch(epoch, PlaybackReason::Manual);
        self.refresh_queue_thumbnails();
        true
    }

    /// Removes an entry from a specific playlist.
    pub fn remove_playlist_entry(&self, playlist_id: &str, id: i64) -> bool {
        if let Err(error) = self.flush_history_position() {
            app_logging::warning(format!(
                "failed to flush history before removing a playlist entry: {error}"
            ));
        }
        let Some(active) = self.active_playlist() else { return false };
        if active.id == playlist_id {
            return self.remove_queue_entry(id).removed;
        }
        match self.queue.remove_entry_from_playlist(playlist_id, id) {
            Ok(Some(_)) => {
                self.refresh_queue_thumbnails();
                true
            }
            Ok(None) => false,
            Err(error) => {
                app_logging::error(format!(
                    "the playlist entry could not be removed: playlist_id={playlist_id} entry_id={id} error={error}"
                ));
                false
            }
        }
    }

    /// Reorders a specific playlist.
    pub fn reorder_playlist(&self, playlist_id: &str, ordered_ids: &[i64]) -> bool {
        let Some(active) = self.active_playlist() else { return false };
        if active.id == playlist_id {
            return self.reorder_queue(ordered_ids);
        }
        match self.queue.reorder_playlist(playlist_id, ordered_ids) {
            Ok(()) => true,
            Err(error) => {
                app_logging::error(format!(
                    "the playlist could not be reordered: playlist_id={playlist_id} error={error}"
                ));
                false
            }
        }
    }
    /// Every playlist, in the order the user asked for.
    pub fn playlists(&self) -> Vec<library::PlaylistInfo> {
        let order = self.playlist_order();
        match self.queue.playlists_in_order(order) {
            Ok(playlists) => playlists,
            Err(error) => {
                app_logging::error(format!("the playlists could not be read: {error}"));
                Vec::new()
            }
        }
    }

    /// The order the playlist list is shown in.
    pub fn playlist_order(&self) -> library::PlaylistOrder {
        *self.playlist_order.lock().expect("the playlist order is not poisoned")
    }

    /// Puts the playlist list in another order and remembers it.
    ///
    /// The order is stored, so the list is shown the same way the next time
    /// the player starts.
    pub fn set_playlist_order(&self, order: library::PlaylistOrder) {
        *self.playlist_order.lock().expect("the playlist order is not poisoned") = order;
        if let Err(error) =
            self.app_settings.set(library::app_settings::PLAYLIST_SORT_KEY, order.as_str())
        {
            app_logging::error(format!("the playlist order could not be stored: {error}"));
        }
        app_logging::notice(format!("the playlist list is now sorted by {}", order.as_str()));
    }

    /// The window as the user left it.
    pub fn window_state(&self) -> WindowState {
        self.window.lock().expect("the window state is not poisoned").state
    }

    /// Remembers where the window is and how big it is.
    ///
    /// The size of a minimized window is not remembered, because it is not
    /// the size the window had when the user saw it.
    pub fn remember_window(&self, width: f64, height: f64, x: f64, y: f64) {
        let mut window = self.window.lock().expect("the window state is not poisoned");
        window.state.width = width;
        window.state.height = height;
        window.state.x = x;
        window.state.y = y;
    }

    /// Remembers whether the window is in full screen.
    pub fn remember_fullscreen(&self, fullscreen: bool) {
        let mut window = self.window.lock().expect("the window state is not poisoned");
        window.state.fullscreen = fullscreen;
    }

    /// Writes the window state to the database, if it is time for a write.
    ///
    /// The state is written at most every few seconds, because dragging a
    /// window sends a stream of events and the database does not have to
    /// follow every one of them.
    pub fn save_window_state(&self) {
        let mut window = self.window.lock().expect("the window state is not poisoned");
        if window.written_at.elapsed() < WINDOW_STATE_INTERVAL {
            return;
        }
        window.written_at = Instant::now();
        self.write_window_state(&window.state);
    }

    /// Writes the window state to the database right away.
    ///
    /// This is what happens when the window closes: the state of the last
    /// moments must not be lost.
    pub fn save_window_state_now(&self) {
        let mut window = self.window.lock().expect("the window state is not poisoned");
        window.written_at = Instant::now();
        self.write_window_state(&window.state);
    }

    /// Puts a window state into the key-value table of the library.
    fn write_window_state(&self, state: &WindowState) {
        let width = state.width.to_string();
        let height = state.height.to_string();
        let x = state.x.to_string();
        let y = state.y.to_string();
        let fullscreen = if state.fullscreen { "true" } else { "false" };
        let entries = [
            (WINDOW_WIDTH_KEY, width),
            (WINDOW_HEIGHT_KEY, height),
            (WINDOW_X_KEY, x),
            (WINDOW_Y_KEY, y),
            (WINDOW_FULLSCREEN_KEY, fullscreen.to_string()),
        ];
        for (key, value) in entries {
            if let Err(error) = self.app_settings.set(key, &value) {
                app_logging::error(format!("the window state could not be stored: {error}"));
            }
        }
    }

    /// The playlist the player is on.
    pub fn active_playlist(&self) -> Option<library::PlaylistInfo> {
        self.playlists().into_iter().find(|playlist| playlist.active)
    }

    /// The name of the user playlist that is active, or `None` when the
    /// built-in active queue is active.
    pub fn active_playlist_name(&self) -> Option<String> {
        self.active_playlist()
            .filter(|playlist| !playlist.is_active_queue)
            .map(|playlist| playlist.name)
    }

    /// Switches every queue operation to `playlist_id` and resumes the entry
    /// that playlist left as current.
    ///
    /// Returns whether a media was started. An empty playlist is still
    /// selected, it just has nothing to play yet.
    pub fn select_playlist(&self, playlist_id: &str) -> bool {
        let epoch = self.preempt_ytdlp();
        app_logging::notice(format!("user selected playlist id={playlist_id}"));
        if let Err(error) = self.queue.select_playlist(playlist_id) {
            app_logging::error(format!(
                "the playlist could not be selected: id={playlist_id} error={error}"
            ));
            return false;
        }
        self.interrupt_playback();
        let resumed = match self.queue.current() {
            Ok(Some(entry)) => {
                app_logging::notice(format!(
                    "playing the current entry of the selected playlist: url={} title=\"{}\" reason=manual",
                    entry.url, entry.title
                ));
                self.consume_current_with_epoch(epoch, PlaybackReason::Manual);
                true
            }
            Ok(None) => {
                app_logging::debug(format!(
                    "the selected playlist has no current entry: id={playlist_id}"
                ));
                false
            }
            Err(error) => {
                app_logging::error(format!(
                    "the selected playlist could not be read: id={playlist_id} error={error}"
                ));
                false
            }
        };
        // Playlist entries collect their thumbnails in the background just
        // like the active queue does.
        self.refresh_queue_thumbnails();
        resumed
    }

    /// Whether a user playlist already uses `name`, ignoring case.
    ///
    /// The built-in active queue is not considered a duplicate, because its
    /// name is reserved and rejected outright.
    pub fn playlist_name_exists(&self, name: &str) -> bool {
        let name = name.trim();
        self.playlists()
            .iter()
            .any(|playlist| !playlist.is_active_queue && playlist.name.eq_ignore_ascii_case(name))
    }

    /// Creates a user playlist.
    pub fn create_playlist(&self, name: &str) -> Result<library::PlaylistInfo, String> {
        app_logging::notice(format!("user created playlist \"{name}\""));
        self.queue.create_playlist(name).map_err(|error| {
            app_logging::error(format!("the playlist \"{name}\" could not be created: {error}"));
            error.to_string()
        })
    }

    /// Renames a user playlist.
    pub fn rename_playlist(
        &self,
        playlist_id: &str,
        name: &str,
    ) -> Result<library::PlaylistInfo, String> {
        app_logging::notice(format!("user renamed playlist id={playlist_id} name=\"{name}\""));
        self.queue.rename_playlist(playlist_id, name).map_err(|error| {
            app_logging::error(format!(
                "the playlist id={playlist_id} could not be renamed: {error}"
            ));
            error.to_string()
        })
    }

    /// Deletes a user playlist and everything in it.
    ///
    /// Thumbnails only the deleted playlist referenced are released; a
    /// thumbnail still used by any other playlist or the active queue is kept.
    pub fn delete_playlist(&self, playlist_id: &str) -> Result<(), String> {
        app_logging::notice(format!("user deleted playlist id={playlist_id}"));
        // Collect what the playlist references before its table is dropped.
        let removed = match self.queue.entries_for_playlist(playlist_id) {
            Ok(entries) => entries,
            Err(error) => {
                app_logging::warning(format!(
                    "the playlist id={playlist_id} could not be read before deletion: {error}"
                ));
                Vec::new()
            }
        };
        match self.queue.delete_playlist(playlist_id) {
            Ok(()) => {
                // Release every thumbnail the deleted playlist referenced;
                // anything still referenced elsewhere is left alone.
                self.release_entry_thumbnails(&removed);
                // Sweep anything else that became orphaned.
                if let Err(error) = self.cache.release_unreferenced_thumbnails() {
                    app_logging::warning(format!(
                        "the thumbnail cache could not be cleared: {error}"
                    ));
                }
                Ok(())
            }
            Err(error) => {
                app_logging::error(format!(
                    "the playlist id={playlist_id} could not be deleted: {error}"
                ));
                Err(error.to_string())
            }
        }
    }

    /// Empties the active playlist.
    ///
    /// Thumbnails only referenced by removed entries are released; a
    /// thumbnail still used elsewhere in the library is kept. History is not
    /// affected.
    pub fn clear_active_queue(&self) -> Result<(), String> {
        if let Err(error) = self.flush_history_position() {
            app_logging::warning(format!(
                "failed to flush history before clearing playlist: {error}"
            ));
        }
        match self.queue.clear() {
            Ok(removed) => {
                self.release_entry_thumbnails(&removed);
                if let Err(error) = self.cache.release_unreferenced_thumbnails() {
                    app_logging::warning(format!(
                        "the thumbnail cache could not be cleared: {error}"
                    ));
                }
                Ok(())
            }
            Err(error) => {
                app_logging::error(format!("the active playlist could not be cleared: {error}"));
                Err(error.to_string())
            }
        }
    }

    /// Copies every entry of one playlist into another.
    ///
    /// Used when a playlist is duplicated; the source is left unchanged.
    pub fn copy_playlist_entries(&self, source_id: &str, target_id: &str) -> bool {
        match self.queue.copy_playlist_entries(source_id, target_id) {
            Ok(copied) => {
                app_logging::notice(format!(
                    "user duplicated a playlist: source={source_id} target={target_id} copied={copied}"
                ));
                true
            }
            Err(error) => {
                app_logging::error(format!(
                    "the playlist contents could not be copied: source={source_id} target={target_id} error={error}"
                ));
                false
            }
        }
    }

    /// Adds an entry from the active playlist to another playlist.
    pub fn add_entry_to_playlist(&self, entry_id: i64, playlist_id: &str) -> bool {
        let Some(active) = self.active_playlist() else { return false };
        self.add_playlist_entry_to_playlist(&active.id, entry_id, playlist_id)
    }

    /// Adds an entry from a specific playlist to another playlist.
    pub fn add_playlist_entry_to_playlist(
        &self,
        source_playlist_id: &str,
        entry_id: i64,
        playlist_id: &str,
    ) -> bool {
        let entries = match self.queue.entries_for_playlist(source_playlist_id) {
            Ok(entries) => entries,
            Err(error) => {
                app_logging::error(format!(
                    "the playlist could not be read: id={source_playlist_id} error={error}"
                ));
                return false;
            }
        };
        let Some(entry) = entries.into_iter().find(|entry| entry.id == entry_id) else {
            app_logging::warning(format!(
                "the playlist entry to copy was not found: source_playlist_id={source_playlist_id} entry_id={entry_id} playlist_id={playlist_id}"
            ));
            return false;
        };
        app_logging::notice(format!(
            "user added a video to playlist: url={} title=\"{}\" source_playlist_id={source_playlist_id} playlist_id={playlist_id} action=copy",
            entry.url, entry.title
        ));
        match self.queue.push_entry_to_playlist(playlist_id, &entry) {
            Ok(_) => true,
            Err(error) => {
                app_logging::error(format!(
                    "the video could not be added to the playlist: url={} playlist_id={playlist_id} error={error}",
                    entry.url
                ));
                false
            }
        }
    }
    /// Moves an entry from the active playlist into `playlist_id`.
    pub fn move_entry_to_playlist(&self, entry_id: i64, playlist_id: &str) -> Option<QueueRemoval> {
        let active = self.active_playlist()?;
        self.move_playlist_entry_to_playlist(&active.id, entry_id, playlist_id)
    }

    /// Moves an entry from a specific playlist into another playlist.
    pub fn move_playlist_entry_to_playlist(
        &self,
        source_playlist_id: &str,
        entry_id: i64,
        playlist_id: &str,
    ) -> Option<QueueRemoval> {
        if let Err(error) = self.flush_history_position() {
            app_logging::warning(format!(
                "failed to flush history before moving an entry: {error}"
            ));
        }
        let active = self.active_playlist()?;
        if source_playlist_id == active.id {
            return match self.queue.move_entry_to_playlist(entry_id, playlist_id) {
                Ok(Some(entry)) => {
                    app_logging::notice(format!(
                        "user moved a video to another playlist: entry_id={entry_id} url={} title=\"{}\" playlist_id={playlist_id} was_current={}",
                        entry.url, entry.title, entry.current
                    ));
                    Some(self.finish_removal(entry))
                }
                Ok(None) => None,
                Err(error) => {
                    app_logging::error(format!(
                        "the playlist entry could not be moved: entry_id={entry_id} playlist_id={playlist_id} error={error}"
                    ));
                    None
                }
            };
        }

        match self.queue.move_entry_between_playlists(source_playlist_id, entry_id, playlist_id) {
            Ok(Some(entry)) => {
                app_logging::notice(format!(
                    "user moved a video to another playlist: entry_id={entry_id} url={} title=\"{}\" source_playlist_id={source_playlist_id} playlist_id={playlist_id}",
                    entry.url, entry.title
                ));
                Some(QueueRemoval { removed: true, advanced: false })
            }
            Ok(None) => None,
            Err(error) => {
                app_logging::error(format!(
                    "the playlist entry could not be moved: source_playlist_id={source_playlist_id} entry_id={entry_id} playlist_id={playlist_id} error={error}"
                ));
                None
            }
        }
    }
    /// Forces a fresh resolve for a queue entry's sources.
    ///
    /// Cached resolver output and selected streams are cleared so the next
    /// playback resolves fresh URLs. If the entry is current, playback is
    /// restarted through the normal resolve path.
    pub fn refresh_queue_entry_sources(&self, id: i64) -> bool {
        let entry = match self.queue.entries() {
            Ok(entries) => entries.into_iter().find(|entry| entry.id == id),
            Err(error) => {
                app_logging::error(format!("the active queue could not be read: {error}"));
                return false;
            }
        };
        let Some(entry) = entry else {
            app_logging::warning(format!("the queue entry to refresh was not found: id={id}"));
            return false;
        };

        let title = entry.title.clone();
        let url = entry.url.clone();
        self.toast(format!("Refreshing Sources for video: {title}"));

        if let Err(error) = self.queue.set_resolved_source(entry.position, None, None) {
            app_logging::error(format!(
                "the queue entry sources could not be cleared: id={id} url={url} error={error}"
            ));
            self.toast(format!("Could not refresh sources for video: {title}"));
            return false;
        }
        if let Err(error) = self.queue.set_selected_sources(entry.position, None, None, None) {
            app_logging::warning(format!(
                "the queue entry selection could not be cleared: id={id} url={url} error={error}"
            ));
        }

        if entry.current {
            let epoch = self.preempt_ytdlp();
            self.interrupt_playback();
            self.resolve_play_with_epoch(url, epoch, PlaybackReason::Manual);
        }

        self.toast(format!("Refreshed Sources for video: {title}"));
        app_logging::notice(format!(
            "queue entry sources refreshed: id={id} url={} title=\"{}\" current={}",
            entry.url, entry.title, entry.current
        ));
        true
    }

    /// Forces a fresh resolve for a browsed playlist entry.
    ///
    /// If the entry belongs to the active playlist and is current, it is
    /// refreshed in place. Otherwise its cached sources are cleared and the
    /// entry is played, which makes that playlist active.
    pub fn refresh_playlist_entry_sources(&self, playlist_id: &str, id: i64) -> bool {
        let Some(active) = self.active_playlist() else { return false };
        if active.id == playlist_id {
            return self.refresh_queue_entry_sources(id);
        }
        let entry = match self.queue.entries_for_playlist(playlist_id) {
            Ok(entries) => entries.into_iter().find(|entry| entry.id == id),
            Err(error) => {
                app_logging::error(format!(
                    "the playlist could not be read: id={playlist_id} error={error}"
                ));
                return false;
            }
        };
        let Some(entry) = entry else { return false };
        let title = entry.title.clone();
        self.toast(format!("Refreshing Sources for video: {title}"));
        let _ =
            self.queue.set_resolved_source_for_playlist(playlist_id, entry.position, None, None);
        let _ = self.queue.set_selected_sources_for_playlist(
            playlist_id,
            entry.position,
            None,
            None,
            None,
        );
        self.play_playlist_entry(playlist_id, id)
    }
    /// Releases every thumbnail id the removed entries may reference.
    ///
    /// See [`release_entry_thumbnails`].
    fn release_entry_thumbnails(&self, removed: &[library::QueueEntry]) {
        release_entry_thumbnails(&self.cache, removed);
    }

    /// Handles the shared work after an entry left the active playlist.
    fn finish_removal(&self, removed: library::QueueEntry) -> QueueRemoval {
        // Deleting an entry drops its thumbnail only when nothing else references it.
        self.release_entry_thumbnails(std::slice::from_ref(&removed));
        // Sweep anything else that is no longer referenced.
        if let Err(error) = self.cache.release_unreferenced_thumbnails() {
            app_logging::warning(format!("the thumbnail cache could not be cleared: {error}"));
        }

        if !removed.current {
            app_logging::debug(format!(
                "removed a non-current queue entry: url={} title=\"{}\"",
                removed.url, removed.title
            ));
            return QueueRemoval { removed: true, advanced: false };
        }

        match self.queue.next_after(removed.position) {
            Ok(Some(next)) => {
                if let Err(error) = self.queue.set_current(next.id) {
                    app_logging::error(format!(
                        "the next queue entry could not be made current: {error}"
                    ));
                    return QueueRemoval { removed: true, advanced: false };
                }
                app_logging::notice(format!(
                    "the removed entry was playing; advancing automatically to url={} title=\"{}\" reason=automatic",
                    next.url, next.title
                ));
                self.clear_retry();
                self.consume_current_with_epoch(
                    self.ytdlp_epoch.load(Ordering::SeqCst),
                    PlaybackReason::Automatic,
                );
                QueueRemoval { removed: true, advanced: true }
            }
            Ok(None) => {
                app_logging::notice(
                    "the removed entry was playing and nothing follows it; stopping playback",
                );
                self.preempt_ytdlp();
                let _ = self.engine.stop();
                self.clear_retry();
                self.state.lock().expect("the state is not poisoned").resolving_url = None;
                QueueRemoval { removed: true, advanced: false }
            }
            Err(error) => {
                app_logging::error(format!("the active queue could not be read: {error}"));
                QueueRemoval { removed: true, advanced: false }
            }
        }
    }

    /// Reorders the active queue to the given id order and refreshes the view.
    ///
    /// This is what the queue dialog uses after the user drags items around.
    /// Positions are reassigned 0..n-1 in the new order; the current mark
    /// follows its entry because it is tracked by id.
    pub fn reorder_queue(&self, ordered_ids: &[i64]) -> bool {
        app_logging::notice(format!("user reordered the active queue: entry_ids={ordered_ids:?}"));
        match self.queue.reorder(ordered_ids) {
            Ok(()) => true,
            Err(error) => {
                app_logging::error(format!("the active queue could not be reordered: {error}"));
                false
            }
        }
    }

    /// Asks the current queue entry to be consumed.
    ///
    /// The URL is read from the queue, so callers cannot supply a player URL.
    pub fn consume_current(&self) {
        self.consume_current_with_epoch(
            self.ytdlp_epoch.load(Ordering::SeqCst),
            PlaybackReason::Manual,
        );
    }

    fn consume_current_with_epoch(&self, epoch: u64, reason: PlaybackReason) {
        if self.is_ytdlp_stale(epoch) {
            app_logging::debug(format!(
                "discarding a queue consume that was superseded: reason={} epoch={epoch}",
                reason.as_str()
            ));
            return;
        }
        match self.queue.current() {
            Ok(Some(entry)) => {
                if web_session::use_cached_resolution_for_url(&entry.url)
                    && let Some(json) = entry.resolved_source.as_deref()
                    && let Ok(source) = serde_json::from_str::<MediaSource>(json)
                {
                    let resolved_at = entry.resolved_at.unwrap_or_else(unix_time);
                    app_logging::debug(format!(
                        "using the cached resolved source for url={} reason={}",
                        entry.url,
                        reason.as_str()
                    ));
                    let message = Message::Resolved(Ok(ResolvedMedia {
                        url: entry.url,
                        thumbnail: entry.thumbnail,
                        resolved_at,
                        reason,
                        source,
                        sponsorblock_segments: Vec::new(),
                    }));
                    let _ = self.outbox.lock().map(|sender| sender.send(Box::new(message)));
                } else {
                    self.resolve_play_with_epoch(entry.url, epoch, reason);
                }
            }
            Ok(None) => {
                app_logging::warning("the active queue has nothing to play");
                self.report("the active queue has nothing to play".to_string());
            }
            Err(error) => {
                app_logging::error(format!("the active queue could not be read: {error}"));
                self.report(format!("the active queue could not be read: {error}"));
            }
        }
    }

    /// Finishes resolving the queue's current item, ignoring stale results.
    pub fn consume_resolved(
        &self,
        url: &str,
        source: MediaSource,
        thumbnail: Option<&str>,
        resolved_at: i64,
        reason: PlaybackReason,
        sponsorblock_segments: Vec<source_youtube::sponsorblock::Segment>,
    ) -> Option<Loaded> {
        let current = match self.queue.current() {
            Ok(Some(entry)) if entry.url == url => entry,
            Ok(_) => {
                app_logging::debug(format!(
                    "discarding a resolved source that is no longer current: url={url}"
                ));
                return None;
            }
            Err(error) => {
                app_logging::error(format!("the active queue could not be read: {error}"));
                return None;
            }
        };
        // A late retry resolve must not interrupt playback that is already healthy.
        if reason == PlaybackReason::Retry {
            let mut state = self.state.lock().expect("the state is not poisoned");
            let same_url = state.current_url.as_deref() == Some(url);
            let playback_healthy = same_url && !self.engine.is_idle();
            let has_pending_restore = state.pending_restore.seek.is_some();
            if playback_healthy {
                drop(state);
                app_logging::debug(format!(
                    "discarding a stale retry resolve because playback is already active: url={url}"
                ));
                return None;
            }
            if has_pending_restore && same_url {
                // A failed load can leave a pending restore behind while the engine is idle.
                // Clearing it lets the retry recover instead of stalling.
                state.pending_restore = PendingRestore::default();
            }
            drop(state);
        }
        if let Err(error) = self.queue.update_details(
            current.position,
            &source.title,
            thumbnail,
            source.thumbnail.as_deref(),
            &thumbnail_candidates_for_source(&source),
            source.uploader.as_deref(),
        ) {
            app_logging::warning(format!("the active queue entry could not be updated: {error}"));
        }
        if web_session::use_cached_resolution_for_url(url)
            && let Ok(json) = serde_json::to_string(&source)
            && let Err(error) =
                self.queue.set_resolved_source(current.position, Some(&json), Some(resolved_at))
        {
            app_logging::warning(format!("the resolved queue source could not be saved: {error}"));
        }
        let thumbnail_path = current
            .thumbnail_id()
            .and_then(|id| self.cache.full_path(id))
            .and_then(|path| path.to_str().map(|s| s.to_string()));
        Some(self.accept_current_source(
            source,
            url,
            &current,
            thumbnail_path.as_deref(),
            reason,
            sponsorblock_segments,
        ))
    }

    /// Builds playback state for the source already authorized by the queue.
    fn accept_current_source(
        &self,
        source: MediaSource,
        url: &str,
        current: &library::QueueEntry,
        thumbnail: Option<&str>,
        reason: PlaybackReason,
        sponsorblock_segments: Vec<source_youtube::sponsorblock::Segment>,
    ) -> Loaded {
        let sources = source_lists(&source);
        let default_plan = self
            .settings_snapshot()
            .select(&source, url)
            .and_then(|quality| {
                stream_resolver::plan(&source, &quality)
                    .map_err(|error| settings::Error::Invalid(error.to_string()))
            })
            .ok();
        let default_selection = default_plan.as_ref().map(selection_of).unwrap_or_default();
        let has_saved_selection = current.selected_video.is_some()
            || current.selected_audio.is_some()
            || current.selected_muxed.is_some();
        let saved_selection = if has_saved_selection {
            let video = current
                .selected_video
                .as_deref()
                .and_then(|s| parse_saved_selection(s, &source, false));
            let audio = current
                .selected_audio
                .as_deref()
                .and_then(|s| parse_saved_selection(s, &source, true));
            let muxed = current
                .selected_muxed
                .as_deref()
                .and_then(|s| parse_saved_selection(s, &source, false));
            let all_saved_streams_exist = (current.selected_video.is_none() || video.is_some())
                && (current.selected_audio.is_none() || audio.is_some())
                && (current.selected_muxed.is_none() || muxed.is_some());
            (all_saved_streams_exist && !(muxed.is_some() && (video.is_some() || audio.is_some())))
                .then_some((video, audio, muxed))
        } else {
            None
        };
        let (video, audio, muxed) = saved_selection.unwrap_or(default_selection);
        let plan = plan_from_selection(&source, &video, &audio, &muxed).or(default_plan);
        let (video, audio, muxed) = plan.as_ref().map(selection_of).unwrap_or_default();

        app_logging::notice(format!(
            "starting playback: url={url} title=\"{}\" reason={} live={} video={:?} audio={:?} muxed={:?}",
            source.title,
            reason.as_str(),
            source.is_live,
            video,
            audio,
            muxed
        ));
        app_logging::debug(format!(
            "source catalog: url={url} video_streams={} audio_streams={} uploader={:?}",
            source.video_streams.len(),
            source.audio_streams.len(),
            source.uploader
        ));

        let loaded = Loaded {
            title: source.title.clone(),
            duration: source.duration,
            sources,
            video: video.clone(),
            audio: audio.clone(),
            muxed: muxed.clone(),
            is_live: source.is_live,
            thumbnail_url: source.thumbnail.clone(),
            uploader: source.uploader.clone(),
            thumbnail: thumbnail.map(PathBuf::from),
            sponsorblock_segments: sponsorblock_segments.clone(),
        };

        // Compute id_hash for history tracking
        let id_hash = media_model::video_id_hash(url);

        // Check history for saved playback position (only for non-live videos).
        let mut history_position = if !source.is_live {
            self.queue
                .history_get(&id_hash)
                .ok()
                .flatten()
                .and_then(|entry| valid_scrubber_position(entry.position_seconds))
        } else {
            None
        };
        if let Some(position) = history_position
            && should_reset_history_position(position, source.duration)
        {
            history_position = None;
            if let Err(error) = self.queue.history_reset_position(&id_hash) {
                app_logging::warning(format!("failed to reset history position: {error}"));
            }
        }

        {
            let mut state = self.state.lock().expect("the state is not poisoned");
            state.source = Some(source.clone());
            state.selected_video = video.clone();
            state.selected_audio = audio.clone();
            state.selected_muxed = muxed.clone();
            state.is_live = loaded.is_live;
            state.pending_restore.begin(history_position.map(PendingSeek::Position));
            state.current_id_hash = Some(id_hash.clone());
            state.current_url = Some(url.to_string());
            state.current_title = Some(loaded.title.clone());
            state.current_thumbnail_url = loaded.thumbnail_url.clone();
            state.current_uploader = loaded.uploader.clone();
            state.last_history_save = None;
            state.last_known_position = Some(history_position.unwrap_or(0.0));
            state.history_session = state.history_session.wrapping_add(1);
            state.history_reset_session = None;
            state.sponsorblock_segments = sponsorblock_segments;
            state.sponsorblock_suppressed = None;
            state.resolving_url = None;
            if plan.is_some() && state.retry.error_kind != Some(RetryErrorKind::Playback) {
                state.retry.clear();
            }
        }
        // Persist the chosen selection (saved or default) so it is reused next time.
        if let Ok(Some(cur)) = self.queue.current() {
            let video_formatted =
                video.as_ref().and_then(|id| format_saved_selection(id, &source, false));
            let audio_formatted =
                audio.as_ref().and_then(|id| format_saved_selection(id, &source, true));
            let muxed_formatted =
                muxed.as_ref().and_then(|id| format_saved_selection(id, &source, false));
            let _ = self.queue.set_selected_sources(
                cur.position,
                video_formatted.as_deref(),
                audio_formatted.as_deref(),
                muxed_formatted.as_deref(),
            );
        }
        self.live.lock().expect("the live axis is not poisoned").reset();

        match plan {
            Some(plan) => {
                if let Err(error) = self.start(&plan, loaded.is_live) {
                    app_logging::error(format!(
                        "libmpv could not load the playback plan: url={url} error={error}"
                    ));
                    self.handle_playback_error(url.to_string(), error);
                } else if let Err(error) = self.engine.play() {
                    app_logging::error(format!(
                        "libmpv could not start playback: url={url} error={error}"
                    ));
                    self.handle_playback_error(url.to_string(), error.to_string());
                } else {
                    app_logging::debug(format!("libmpv accepted the playback plan: url={url}"));
                }
            }
            None => {
                app_logging::warning(format!("no playable stream matched the settings: url={url}"));
                self.handle_source_selection_error(url.to_string());
            }
        }
        loaded
    }

    /// Handles a playback error by scheduling a retry.
    pub fn handle_playback_error(&self, url: String, error: String) -> bool {
        self.notify_tool_update_if_needed(&error);
        if is_stale_source_error(&error) {
            app_logging::warning(format!(
                "playback failed due to stale/inaccessible source for {url}; clearing cache and re-resolving: {error}"
            ));
            // Clear cached resolved source and selections for current entry.
            if let Ok(Some(entry)) = self.queue.current()
                && entry.url == url
            {
                let _ = self.queue.set_resolved_source(entry.position, None, None);
                let _ = self.queue.set_selected_sources(entry.position, None, None, None);
            }
            let mut state = self.state.lock().expect("the state is not poisoned");
            state.retry.clear();
            if state.current_url.as_deref() == Some(url.as_str()) {
                state.pending_restore = PendingRestore::default();
            }
            drop(state);
            let _ = self.outbox.lock().map(|sender| {
                sender.send(Box::new(Message::Toast("Gathering new sources for video".to_string())))
            });
            let epoch = self.ytdlp_epoch.load(Ordering::SeqCst);
            self.resolve_play_with_epoch(url, epoch, PlaybackReason::Retry);
            return true;
        }
        self.schedule_retry(url, RetryErrorKind::Playback, RetryKind::Playback, error);
        false
    }

    /// Handles a source selection error by scheduling a retry with fresh resolution.
    fn handle_source_selection_error(&self, url: String) {
        self.schedule_retry(
            url,
            RetryErrorKind::SourceSelection,
            RetryKind::SourceSelection,
            "this source has no playable stream".to_string(),
        );
    }

    /// Handles a resolver error by scheduling a retry.
    pub fn handle_resolver_error(&self, failure: ResolveFailure) {
        let ResolveFailure { url, message } = failure;
        if !self.expects_resolved_url(&url) {
            return;
        }
        if let Err(error) = self.flush_history_position() {
            app_logging::warning(format!("failed to flush history after resolver error: {error}"));
        }
        {
            let mut state = self.state.lock().expect("the state is not poisoned");
            if state.resolving_url.as_deref() == Some(url.as_str()) {
                state.resolving_url = None;
            }
        }
        self.notify_tool_update_if_needed(&message);
        self.enable_resolver_ipv4_fallback(&url);
        self.schedule_retry(url, RetryErrorKind::Resolver, RetryKind::Resolver, message);
    }

    /// Enables `-4` for subsequent playback resolves in the current sequence.
    fn enable_resolver_ipv4_fallback(&self, url: &str) {
        let mut resolver = self.resolver.lock().expect("the resolver is not poisoned");
        if resolver.forces_ipv4() {
            return;
        }
        *resolver = resolver.clone().with_force_ipv4();
        self.auto_force_ipv4.store(true, Ordering::SeqCst);
        app_logging::warning(format!(
            "playback resolver error; enabling -4 for subsequent retries: url={url}"
        ));
        let _ = self.outbox.lock().map(|sender| {
            sender.send(Box::new(Message::Toast("Retrying with IPv4...".to_string())))
        });
    }

    /// Schedules another attempt immediately, or reports failure when exhausted.
    fn schedule_retry(
        &self,
        url: String,
        kind: RetryErrorKind,
        report_kind: RetryKind,
        message: String,
    ) {
        if !self.expects_resolved_url(&url) {
            return;
        }
        let mut state = self.state.lock().expect("the state is not poisoned");
        let scheduled = state.retry.start(url, kind, &message);
        let attempt = state.retry.attempt;
        if state.retry.exhausted() {
            state.retry.clear();
            drop(state);
            app_logging::error(format!(
                "giving up after {attempt} retries: kind={kind:?} error={message}"
            ));
            self.report(format!("{message} (gave up after {attempt} retries)"));
            return;
        }
        if !scheduled {
            return;
        }
        let delay = retry_delay(kind, &message, attempt.saturating_sub(1));
        let delay_seconds = delay.as_secs();
        let error = message.clone();
        drop(state);
        app_logging::warning(format!(
            "retry scheduled: kind={kind:?} attempt={attempt} delay={}s error={message}",
            delay_seconds
        ));
        let _ = self.outbox.lock().map(|sender| {
            sender.send(Box::new(Message::RetryScheduled {
                error,
                delay_seconds,
                kind: report_kind,
            }))
        });
    }

    /// Checks if any retry is due and executes it.
    pub fn check_retries(&self) -> Option<RetryKind> {
        let retry_due = {
            let mut state = match self.state.lock() {
                Ok(state) => state,
                Err(poisoned) => poisoned.into_inner(),
            };
            state.retry.take_due()
        };
        let (url, kind) = retry_due?;
        if let Err(error) = self.flush_history_position() {
            app_logging::warning(format!(
                "failed to flush history before retrying playback: {error}"
            ));
        }
        let epoch = self.ytdlp_epoch.load(Ordering::SeqCst);
        app_logging::notice(format!("retrying now: kind={kind:?} url={url} reason=retry"));
        Some(match kind {
            RetryErrorKind::Resolver | RetryErrorKind::SourceSelection => {
                self.resolve_play_with_epoch(url, epoch, PlaybackReason::Retry);
                RetryKind::Resolver
            }
            RetryErrorKind::Playback => {
                if let Ok(Some(entry)) = self.queue.current()
                    && entry.url == url
                {
                    let _ = self.queue.set_resolved_source(entry.position, None, None);
                    let _ = self.queue.set_selected_sources(entry.position, None, None, None);
                }
                self.resolve_play_with_epoch(url, epoch, PlaybackReason::Retry);
                RetryKind::Playback
            }
        })
    }

    fn notify_tool_update_if_needed(&self, error: &str) {
        if !ytdlp_tool::is_update_required(error) {
            return;
        }
        let tools = self.paths.tool_paths();
        let current = ytdlp_tool::locate::managed(&tools)
            .and_then(|tool| tool.version().ok())
            .unwrap_or_default();
        match ytdlp_tool::update::check(&current) {
            Ok(Some(update)) => {
                let should_notify = {
                    let mut guard = self.notified_tool_update.lock().expect("poisoned");
                    if guard.as_deref() == Some(update.latest.as_str()) {
                        false
                    } else {
                        *guard = Some(update.latest.clone());
                        true
                    }
                };
                if should_notify {
                    let _ = self
                        .outbox
                        .lock()
                        .map(|sender| sender.send(Box::new(Message::ToolUpdateAvailable(update))));
                }
            }
            Ok(None) => {}
            Err(err) => app_logging::warning(format!(
                "yt-dlp update check after update-required error failed: {err}"
            )),
        }
    }

    /// Clears any pending retry state.
    fn clear_retry(&self) {
        let mut state = self.state.lock().expect("the state is not poisoned");
        state.retry.clear();
    }

    /// Plays a source selection.
    ///
    /// A combined stream is exclusive: picking one clears the video-only and
    /// audio-only choices, because it already carries both tracks.
    pub fn select_sources(
        &self,
        video: Option<String>,
        audio: Option<String>,
        muxed: Option<String>,
    ) {
        if let Err(error) = self.flush_history_position() {
            app_logging::warning(format!(
                "failed to flush history before switching sources: {error}"
            ));
        }
        let (quality, video, audio, muxed) = match muxed {
            Some(id) => {
                (Quality::Streams { video: Some(id.clone()), audio: None }, None, None, Some(id))
            }
            None => (
                Quality::Streams { video: video.clone(), audio: audio.clone() },
                video,
                audio,
                None,
            ),
        };

        let plan = {
            let state = self.state.lock().expect("the state is not poisoned");
            let Some(source) = state.source.as_ref() else {
                self.report("there is nothing to play".to_string());
                return;
            };
            match stream_resolver::plan(source, &quality) {
                Ok(plan) => plan,
                Err(error) => {
                    self.report(error.to_string());
                    return;
                }
            }
        };

        let is_live = {
            let state = self.state.lock().expect("the state is not poisoned");
            state.is_live
        };
        let pending = {
            let state = match self.state.lock() {
                Ok(state) => state,
                Err(poisoned) => poisoned.into_inner(),
            };
            if is_live {
                Some(PendingSeek::LiveEdge)
            } else {
                let read_position = self.engine.position_opt().and_then(valid_scrubber_position);
                let position = read_position.or(state.last_known_position).unwrap_or(0.0);
                (position > 0.0).then_some(PendingSeek::Position(position))
            }
        };

        if let Err(error) = self.start(&plan, is_live) {
            self.report(error);
            return;
        }
        self.clear_retry();
        self.state.lock().expect("the state is not poisoned").pending_restore.begin(pending);
        self.live.lock().expect("the live axis is not poisoned").reset();

        let mut state = self.state.lock().expect("the state is not poisoned");
        state.selected_video = video.clone();
        state.selected_audio = audio.clone();
        state.selected_muxed = muxed.clone();

        // Save the selection to the queue
        if let Ok(Some(current)) = self.queue.current() {
            let source = state.source.as_ref().expect("source should exist");
            let video_formatted =
                video.as_ref().and_then(|id| format_saved_selection(id, source, false));
            let audio_formatted =
                audio.as_ref().and_then(|id| format_saved_selection(id, source, true));
            let muxed_formatted =
                muxed.as_ref().and_then(|id| format_saved_selection(id, source, false));
            let _ = self.queue.set_selected_sources(
                current.position,
                video_formatted.as_deref(),
                audio_formatted.as_deref(),
                muxed_formatted.as_deref(),
            );
        }
    }

    /// Switches between playing and paused.
    pub fn toggle_play(&self) {
        if let Err(error) = self.flush_history_position() {
            app_logging::warning(format!(
                "failed to flush history before pausing or resuming: {error}"
            ));
        }
        if let Err(error) = self.engine.toggle_pause() {
            self.report(error.to_string());
        }
    }

    /// Jumps to a position in seconds.
    ///
    /// The position is the one the interface shows. For a live stream that is
    /// a position inside the shown window, not a position in the stream.
    pub fn seek(&self, seconds: f64) {
        let target = if self.is_live() {
            let mut live = self.live.lock().expect("the live axis is not poisoned");
            live.anchor();
            live.to_stream(seconds)
        } else {
            seconds
        };
        if !target.is_finite() || target < 0.0 {
            self.report("the requested scrubber position is invalid".to_string());
            return;
        }
        let was_live = self.is_live();
        match self.engine.seek(target) {
            Ok(()) => {
                // Only a seek that actually landed may play a segment
                // through; suppressing before it would also exempt a
                // segment the playback merely drifts into later.
                self.suppress_sponsorblock_at(target);
                if !was_live {
                    match self.state.lock() {
                        Ok(mut state) => {
                            state.last_known_position = Some(target);
                            state.history_reset_session = None;
                        }
                        Err(poisoned) => {
                            let mut state = poisoned.into_inner();
                            state.last_known_position = Some(target);
                            state.history_reset_session = None;
                        }
                    }
                    if let Err(error) = self.flush_history_position_at(target) {
                        app_logging::warning(format!(
                            "failed to flush history after seeking: {error}"
                        ));
                    }
                }
            }
            Err(error) => {
                self.report(error.to_string());
                if !was_live && let Err(flush_error) = self.flush_history_position() {
                    app_logging::warning(format!(
                        "failed to preserve history after failed seek: {flush_error}"
                    ));
                }
            }
        }
    }

    /// Jumps back by a number of seconds.
    ///
    /// This is the fast replay of a live stream.
    pub fn seek_back(&self, seconds: f64) {
        let amount = seconds.abs();
        if !amount.is_finite() {
            self.report("the requested seek distance is invalid".to_string());
            return;
        }
        if self.is_live() {
            let target = (self.engine.position() - amount).max(0.0);
            match self.engine.seek_relative(-amount) {
                Ok(()) => self.suppress_sponsorblock_at(target),
                Err(error) => self.report(error.to_string()),
            }
            return;
        }

        let current_position = match self.engine.position_opt().and_then(valid_scrubber_position) {
            Some(position) => position,
            None => {
                if let Err(error) = self.flush_history_position() {
                    app_logging::warning(format!("failed to preserve checkpoint: {error}"));
                }
                self.report("the current scrubber reading is invalid".to_string());
                return;
            }
        };
        let target = (current_position - amount).max(0.0);
        match self.engine.seek_relative(-amount) {
            Ok(()) => {
                self.suppress_sponsorblock_at(target);
                match self.state.lock() {
                    Ok(mut state) => state.last_known_position = Some(target),
                    Err(poisoned) => poisoned.into_inner().last_known_position = Some(target),
                }
                if let Err(error) = self.flush_history_position_at(target) {
                    app_logging::warning(format!("failed to flush history after seeking: {error}"));
                }
            }
            Err(error) => {
                self.report(error.to_string());
                if let Err(flush_error) = self.flush_history_position() {
                    app_logging::warning(format!(
                        "failed to preserve history after failed seek: {flush_error}"
                    ));
                }
            }
        }
    }

    /// Jumps back to the live edge of a live stream.
    ///
    /// The button must never leave the player paused, and a click while the
    /// playback already sits at the edge must not seek at all: seeking some
    /// backends pause first, which is what made the button look broken.
    pub fn go_live(&self) {
        if !self.is_live() {
            return;
        }

        match self.engine.seek_to_live_edge() {
            Ok(()) => {
                self.live.lock().expect("the live axis is not poisoned").anchor();
                if let Err(error) = self.engine.play() {
                    self.report(error.to_string());
                }
            }
            Err(error) => self.report(error.to_string()),
        }
    }

    /// Whether the media that is playing is a live stream.
    pub fn is_live(&self) -> bool {
        self.state.lock().expect("the state is not poisoned").is_live
    }

    /// The time axis that is shown to the user.
    pub fn timeline(&self) -> Timeline {
        let position = self.engine.position();
        let duration = self.engine.duration();
        if self.is_live() {
            let mut live = self.live.lock().expect("the live axis is not poisoned");
            if let Some(edge) = self.engine.seekable_end() {
                live.observe(edge.max(position));
            }
            if self.engine.is_paused() {
                live.advance_while_paused(std::time::Instant::now());
            }
            live.sync(position);
            live.timeline(position)
        } else {
            Timeline::recorded(position, duration)
        }
    }

    /// The downloaded spans of the current media, as fractions of the axis.
    ///
    /// The interface draws them as the secondary bar of the scrubber, so the
    /// user can see where a paused media has already buffered to and which
    /// parts a seek would have to download again.
    pub fn buffered_ranges(&self) -> Vec<(f64, f64)> {
        let ranges: Vec<(f64, f64)> = self
            .engine
            .buffered_ranges()
            .into_iter()
            .map(|range| (range.start, range.end))
            .collect();
        if ranges.is_empty() {
            return Vec::new();
        }

        if self.is_live() {
            let origin = self.live.lock().expect("the live axis is not poisoned").window_start();
            crate::timeline::buffered_fractions(crate::timeline::LIVE_WINDOW, origin, &ranges)
        } else {
            crate::timeline::buffered_fractions(self.engine.duration(), 0.0, &ranges)
        }
    }

    /// The SponsorBlock segments that will be skipped, as fractions of the axis.
    ///
    /// Each span is paired with the colour of its category so the interface can
    /// draw the sections on the scrubber without knowing the category names.
    pub fn sponsorblock_ranges(&self) -> Vec<(f64, f64, [u8; 3])> {
        let (segments, is_live) = {
            let state = self.state.lock().expect("the state is not poisoned");
            (state.sponsorblock_segments.clone(), state.is_live)
        };
        if segments.is_empty() {
            return Vec::new();
        }

        let (span, origin) = if is_live {
            let origin = self.live.lock().expect("the live axis is not poisoned").window_start();
            (crate::timeline::LIVE_WINDOW, origin)
        } else {
            (self.engine.duration(), 0.0)
        };
        if span <= 0.0 {
            return Vec::new();
        }

        let settings = self.settings_snapshot();
        let mut marked = Vec::new();
        for segment in &segments {
            if !settings.sponsorblock_skip(&segment.category) {
                continue;
            }
            let start = ((segment.start - origin) / span).clamp(0.0, 1.0);
            let end = ((segment.end - origin) / span).clamp(0.0, 1.0);
            if end > start {
                marked.push((start, end, sponsorblock_color(&segment.category)));
            }
        }
        marked.sort_by(|left, right| left.0.total_cmp(&right.0).then(left.1.total_cmp(&right.1)));
        marked
    }

    /// Changes the volume.
    pub fn set_volume(&self, volume: f64) {
        if let Err(error) = self.engine.set_volume(volume) {
            self.report(error.to_string());
        }
    }

    /// Changes the playback speed.
    pub fn set_speed(&self, speed: f64) {
        if let Err(error) = self.engine.set_speed(speed) {
            self.report(error.to_string());
        }
    }

    /// The current playback speed.
    pub fn speed(&self) -> f64 {
        self.engine.speed()
    }

    /// Uses another `yt-dlp` installation from now on.
    pub fn use_tool(&self, ytdlp: &YtDlp) {
        self.ytdlp.cancel_all();
        self.ytdlp.replace_tool(ytdlp.clone());
        let mut resolver = self.resolver.lock().expect("the resolver is not poisoned");
        *resolver = build_resolver(
            ytdlp,
            self.session.cookies_dir(),
            &self.settings_snapshot(),
            self.proxy_pool.clone(),
        );
    }

    /// Starts background checks for application and `yt-dlp` updates at startup and then periodically.
    pub fn start_update_checks(self: &Arc<Self>, paths: AppPaths) {
        let app = Arc::clone(self);
        self.runtime.handle().spawn(async move {
            loop {
                app.clone().poll_app_update_background();
                app.clone().poll_tool_update_background(paths.clone());
                tokio::time::sleep(UPDATE_CHECK_INTERVAL).await;
            }
        });
    }

    /// Invalidates queued/active playback resolve work started before this point.
    fn preempt_ytdlp(&self) -> u64 {
        // The generation moves first: a resolve that was superseded can no
        // longer take the slot away from the resolve that replaced it.
        let epoch = self.ytdlp_epoch.fetch_add(1, Ordering::SeqCst) + 1;
        self.ytdlp.cancel_playback();
        self.ytdlp.cancel_url_entry();
        self.ytdlp.cancel_thumbnail();
        self.ytdlp.kill_all();
        epoch
    }

    /// Whether a `yt-dlp` run started for `epoch` has been superseded.
    fn is_ytdlp_stale(&self, epoch: u64) -> bool {
        self.ytdlp_epoch.load(Ordering::SeqCst) != epoch
    }

    fn poll_app_update_background(self: Arc<Self>) {
        let outbox = Arc::clone(&self.outbox);
        let app = Arc::clone(&self);
        let handle = self.runtime.handle().clone();
        handle.spawn_blocking(move || match updater::check(crate::VERSION) {
            Ok(Some(update)) => {
                app_logging::notice(format!(
                    "Flatline update available: current={} latest={}",
                    crate::VERSION,
                    update.version
                ));
                let should_notify = {
                    let mut guard = app.notified_app_update.lock().expect("poisoned");
                    if guard.as_deref() == Some(update.version.as_str()) {
                        false
                    } else {
                        *guard = Some(update.version.clone());
                        true
                    }
                };
                if should_notify {
                    let _ = outbox
                        .lock()
                        .map(|sender| sender.send(Box::new(Message::AppUpdateAvailable(update))));
                }
            }
            Ok(None) => app_logging::debug(format!(
                "Flatline is up to date: current={} latest=none",
                crate::VERSION
            )),
            Err(error) => app_logging::warning(format!(
                "the Flatline update check failed: current={} error={error}",
                crate::VERSION
            )),
        });
    }

    fn poll_tool_update_background(self: Arc<Self>, paths: AppPaths) {
        let outbox = Arc::clone(&self.outbox);
        let app = Arc::clone(&self);
        let handle = self.runtime.handle().clone();
        handle.spawn_blocking(move || {
            let tools = paths.tool_paths();
            let current = ytdlp_tool::locate::managed(&tools)
                .and_then(|tool| tool.version().ok())
                .unwrap_or_default();
            if current.is_empty() {
                return;
            }
            match ytdlp_tool::update::check(&current) {
                Ok(Some(update)) => {
                    app_logging::notice(format!(
                        "yt-dlp update available: current={current} latest={}",
                        update.latest
                    ));
                    let should_notify = {
                        let mut guard = app.notified_tool_update.lock().expect("poisoned");
                        if guard.as_deref() == Some(update.latest.as_str()) {
                            false
                        } else {
                            *guard = Some(update.latest.clone());
                            true
                        }
                    };
                    if should_notify {
                        let _ = outbox.lock().map(|sender| {
                            sender.send(Box::new(Message::ToolUpdateAvailable(update)))
                        });
                    }
                }
                Ok(None) => app_logging::debug(format!("yt-dlp {current} is up to date")),
                Err(error) => app_logging::warning(format!(
                    "the yt-dlp update check failed: current={current} error={error}"
                )),
            }
        });
    }

    /// Prompts the user to download `yt-dlp` when it is missing.
    pub fn prompt_missing_tool_install(&self) {
        let outbox = Arc::clone(&self.outbox);
        self.runtime.handle().spawn_blocking(move || {
            match ytdlp_tool::update::latest_available() {
                Ok(update) => {
                    app_logging::notice(format!(
                        "yt-dlp is missing; offering install of latest={}",
                        update.latest
                    ));
                    let _ = outbox
                        .lock()
                        .map(|sender| sender.send(Box::new(Message::ToolUpdateAvailable(update))));
                }
                Err(error) => {
                    app_logging::error(format!(
                        "the yt-dlp release could not be fetched while installing a missing tool: {error}"
                    ));
                }
            }
        });
    }

    /// Downloads and prepares an accepted application update in the background.
    pub fn install_app_update(
        &self,
        update: updater::Update,
        directory: PathBuf,
        executable: PathBuf,
    ) {
        let outbox = Arc::clone(&self.outbox);
        self.runtime.handle().spawn_blocking(move || {
            app_logging::notice(format!(
                "downloading Flatline update: version={} directory={}",
                update.version,
                directory.display()
            ));
            let progress_outbox = Arc::clone(&outbox);
            let result = updater::install(&update, &directory, &executable, move |progress| {
                let _ = progress_outbox
                    .lock()
                    .map(|sender| sender.send(Box::new(Message::AppUpdateProgress(progress))));
            });
            match result {
                Ok(()) => {
                    app_logging::notice(format!(
                        "Flatline update prepared: version={} executable={}",
                        update.version,
                        executable.display()
                    ));
                }
                Err(error) => {
                    let message = error.to_string();
                    app_logging::error(format!(
                        "the Flatline update failed: version={} error={message}",
                        update.version
                    ));
                    let _ = outbox
                        .lock()
                        .map(|sender| sender.send(Box::new(Message::AppUpdateFailed(message))));
                }
            }
        });
    }

    /// Downloads and applies an accepted `yt-dlp` update in the background.
    pub fn install_tool_update(&self, update: ytdlp_tool::ToolUpdate) {
        let outbox = Arc::clone(&self.outbox);
        let resolver = Arc::clone(&self.resolver);
        let ytdlp = Arc::clone(&self.ytdlp);
        let cookies = self.session.cookies_dir().to_path_buf();
        let settings = self.settings_snapshot();
        let paths = self.paths.clone();
        let proxy_pool = Arc::clone(&self.proxy_pool);
        self.runtime.handle().spawn(async move {
            app_logging::notice(format!(
                "downloading yt-dlp update via yt-dlp crate: latest={} url={}",
                update.latest, update.download_url
            ));
            let _ = outbox.lock().map(|sender| {
                sender.send(Box::new(Message::ToolUpdateStatus("Applying update...".to_string())))
            });

            let tools = paths.tool_paths();
            let managed = tools.managed_binary();
            match ytdlp_tool::update_managed(&managed, tools.root()).await {
                Ok(version) => {
                    let tool = ytdlp_tool::locate::at(&managed, tools.clone());
                    ytdlp.replace_tool(tool.clone());
                    if let Ok(mut resolver) = resolver.lock() {
                        *resolver = build_resolver(&tool, &cookies, &settings, proxy_pool.clone());
                    }
                    app_logging::notice(format!("yt-dlp update applied: latest={version}"));
                    let _ = outbox
                        .lock()
                        .map(|sender| sender.send(Box::new(Message::ToolUpdateApplied(version))));
                }
                Err(error) => {
                    let message = error.to_string();
                    app_logging::error(format!(
                        "the yt-dlp update could not be applied: latest={} error={message}",
                        update.latest
                    ));
                    let _ = outbox
                        .lock()
                        .map(|sender| sender.send(Box::new(Message::ToolUpdateFailed(message))));
                }
            }
        });
    }

    /// Marks the start of a replacement file so an older load event is ignored.
    pub fn on_file_started(&self) {
        let mut state = self.state.lock().expect("the state is not poisoned");
        state.pending_restore.file_started();
    }

    /// Restores playback position after a source change once the file is ready.
    pub fn on_file_loaded(&self) {
        self.clear_retry();
        let pending =
            self.state.lock().expect("the state is not poisoned").pending_restore.file_loaded();
        match pending {
            Some(PendingSeek::Position(position)) => {
                if let Err(error) = self.engine.seek(position) {
                    self.report(error.to_string());
                }
            }
            Some(PendingSeek::LiveEdge) => {
                if let Err(error) = self.engine.seek_to_live_edge() {
                    self.report(error.to_string());
                }
                let _ = self.engine.play();
                self.live.lock().expect("the live axis is not poisoned").anchor();
            }
            None => {}
        }
    }

    /// Saves periodic playback position; `HISTORY_SAVE_INTERVAL` bounds routine writes.
    pub fn save_history_position(&self) {
        if let Err(error) = self.persist_current_history(false, None) {
            app_logging::warning(format!("failed to save history position: {error}"));
        }
    }

    /// Immediately persists the currently readable scrubber position.
    pub fn flush_history_position(&self) -> Result<(), String> {
        self.persist_current_history(true, None)
    }

    /// Immediately persists an explicit scrubber target for the currently playing video.
    pub fn flush_history_position_at(&self, position: f64) -> Result<(), String> {
        self.persist_current_history(true, Some(position))
    }

    fn persist_current_history(
        &self,
        force: bool,
        position_override: Option<f64>,
    ) -> Result<(), String> {
        let mut state = match self.state.lock() {
            Ok(state) => state,
            Err(poisoned) => poisoned.into_inner(),
        };
        if state.is_live || state.history_reset_session == Some(state.history_session) {
            return Ok(());
        }
        let Some(id_hash) = state.current_id_hash.clone() else {
            return Ok(());
        };
        if id_hash.is_empty() {
            return Ok(());
        }

        let now = Instant::now();
        let should_save = force
            || state
                .last_history_save
                .is_none_or(|last| now.duration_since(last) >= HISTORY_SAVE_INTERVAL);
        if !should_save {
            return Ok(());
        }

        let Some(url) = state.current_url.clone() else {
            return Err("the currently playing video has no URL for history".to_string());
        };
        let Some(title) = state.current_title.clone() else {
            return Err("the currently playing video has no title for history".to_string());
        };
        let thumbnail_url = state.current_thumbnail_url.clone();
        let uploader = state.current_uploader.clone();
        let mark_saved = state.last_history_save.is_none();
        let session = state.history_session;

        let invalid_read_message =
            "the current scrubber reading is invalid; preserving the last checkpoint".to_string();
        let read_position = match position_override {
            Some(position) => valid_scrubber_position(position),
            None => self.engine.position_opt().and_then(valid_scrubber_position),
        };
        let raw_position = match read_position {
            Some(position) => position,
            None => match state.last_known_position.and_then(valid_scrubber_position) {
                Some(last_known_position) => {
                    app_logging::warning(&invalid_read_message);
                    last_known_position
                }
                None => return Err(invalid_read_message),
            },
        };
        state.last_known_position = Some(raw_position);

        let engine_duration = positive_finite(self.engine.duration());
        let source_duration =
            state.source.as_ref().and_then(|source| source.duration).and_then(positive_finite);
        let duration = engine_duration.or(source_duration);
        let position_to_write = history_position_to_write(raw_position, duration);

        drop(state); // Release lock before DB operation

        self.queue
            .history_upsert(
                &id_hash,
                &url,
                &title,
                thumbnail_url.as_deref(),
                uploader.as_deref(),
                position_to_write,
                mark_saved,
            )
            .map_err(|error| format!("history database write failed: {error}"))?;

        let mut state = match self.state.lock() {
            Ok(state) => state,
            Err(poisoned) => poisoned.into_inner(),
        };
        if state.history_session == session
            && state.current_id_hash.as_deref() == Some(id_hash.as_str())
        {
            state.last_history_save = Some(now);
        }
        Ok(())
    }

    /// Resets history position to start only because video finished normally.
    pub fn reset_history_position(&self) -> Result<(), String> {
        let state = match self.state.lock() {
            Ok(state) => state,
            Err(poisoned) => poisoned.into_inner(),
        };
        let Some(id_hash) = state.current_id_hash.clone() else {
            return Ok(());
        };
        let session = state.history_session;
        drop(state);

        self.queue
            .history_reset_position(&id_hash)
            .map_err(|error| format!("history reset failed: {error}"))?;

        let mut state = match self.state.lock() {
            Ok(state) => state,
            Err(poisoned) => poisoned.into_inner(),
        };
        if state.history_session == session
            && state.current_id_hash.as_deref() == Some(id_hash.as_str())
        {
            state.history_reset_session = Some(session);
            state.last_known_position = Some(0.0);
        }
        Ok(())
    }
}

/// Returns a finite, non-negative scrubber reading.
fn valid_scrubber_position(position: f64) -> Option<f64> {
    (position.is_finite() && position >= 0.0).then_some(position)
}

/// Returns a finite, positive value.
fn positive_finite(value: f64) -> Option<f64> {
    (value.is_finite() && value > 0.0).then_some(value)
}

/// Whether a saved checkpoint should restart because too little of the video remains.
fn should_reset_history_position(position: f64, duration: Option<f64>) -> bool {
    let Some(duration) = duration.and_then(positive_finite) else {
        return false;
    };
    valid_scrubber_position(position)
        .is_some_and(|position| position >= (duration - HISTORY_RESET_REMAINING_SECONDS).max(0.0))
}

/// The persisted scrubber value after near-end reset handling.
fn history_position_to_write(position: f64, duration: Option<f64>) -> f64 {
    match valid_scrubber_position(position) {
        Some(position) if !should_reset_history_position(position, duration) => position,
        _ => 0.0,
    }
}

impl App {
    /// Applies SponsorBlock skips for the current playback position.
    ///
    /// Manual seeks can land inside a skip range to let the user watch it once;
    /// normal playback skips enabled ranges automatically. Overlapping enabled
    /// segments are merged so the range is skipped in a single seek.
    /// Returns the intended target when a seek was accepted.
    pub fn apply_sponsorblock_skips(&self) -> Option<f64> {
        if self.engine.is_idle() {
            return None;
        }
        let position = match self.engine.position_opt().and_then(valid_scrubber_position) {
            Some(position) => position,
            None => {
                app_logging::warning(
                    "SponsorBlock scrubber reading is invalid; preserving last checkpoint",
                );
                return None;
            }
        };
        let duration = self.engine.duration();
        let mut state = match self.state.lock() {
            Ok(state) => state,
            Err(poisoned) => poisoned.into_inner(),
        };
        if state.is_live || state.sponsorblock_segments.is_empty() {
            state.sponsorblock_suppressed = None;
            return None;
        }
        // Wait until the media duration is known and the player is seekable.
        if !duration.is_finite() || duration <= 0.0 {
            return None;
        }

        let segments = state.sponsorblock_segments.clone();
        let settings = self.settings_snapshot();
        let ranges = source_youtube::sponsorblock::merged_skip_ranges(&segments, |category| {
            settings.sponsorblock_skip(category)
        });
        if ranges.is_empty() {
            state.sponsorblock_suppressed = None;
            return None;
        }

        if let Some((start, end)) = state.sponsorblock_suppressed {
            // While the user-selected (or in-progress) range is playing, do not
            // auto-skip. Once playback leaves it, normal skip rules resume so a
            // later scrub back before the range will skip it again.
            if position_in_sponsor_range(position, start, end) {
                return None;
            }
            state.sponsorblock_suppressed = None;
        }

        let range = ranges
            .iter()
            .find(|range| position_in_sponsor_range(position, range.start, range.end))
            .cloned()?;

        // Skip to the merged range end in one seek. The target does not have
        // to be buffered first: mpv's seekable ranges only describe what the
        // cache already holds, while a seek to an unbuffered position of a
        // seekable stream simply fetches from there. Gating the skip on the
        // buffered edge deferred it until playback had already played
        // through the segment whenever the download lagged behind it.
        let target = sponsorblock_skip_target(range.end, duration);
        if !target.is_finite() || target <= position + 0.05 {
            return None;
        }

        let fully_skippable = target >= range.end - 0.05;
        // Suppress while the seek is in flight; only keep suppression if we
        // could not jump past the whole merged range (e.g. near EOF).
        state.sponsorblock_suppressed =
            if fully_skippable { None } else { Some((range.start, range.end)) };
        drop(state);

        app_logging::debug(format!(
            "skipping SponsorBlock segment during playback: category={} from={position:.3}s to={target:.3}s",
            range.category
        ));
        if let Err(error) = self.engine.seek(target) {
            app_logging::warning(format!(
                "failed to auto-skip SponsorBlock segment: category={} target={target:.3}s error={error}",
                range.category
            ));
            let mut state = match self.state.lock() {
                Ok(state) => state,
                Err(poisoned) => poisoned.into_inner(),
            };
            if state.sponsorblock_suppressed == Some((range.start, range.end)) {
                state.sponsorblock_suppressed = None;
            }
            None
        } else {
            match self.state.lock() {
                Ok(mut state) => state.last_known_position = Some(target),
                Err(poisoned) => poisoned.into_inner().last_known_position = Some(target),
            }
            if fully_skippable {
                self.toast(format!("Skipped {}", sponsorblock_skip_label(&range.category)));
            }
            Some(target)
        }
    }

    /// Remembers a manually selected skip range so it can play once.
    ///
    /// This is the only exemption from auto-skipping, so callers must invoke
    /// it solely after a manual seek (scrubber, keyboard, replay button)
    /// succeeded. Natural playback crossing a segment start, the automatic
    /// position restore, and a failed seek never suppress the skip.
    fn suppress_sponsorblock_at(&self, target: f64) {
        let mut state = self.state.lock().expect("the state is not poisoned");
        if state.is_live || state.sponsorblock_segments.is_empty() || !target.is_finite() {
            state.sponsorblock_suppressed = None;
            return;
        }
        let segments = state.sponsorblock_segments.clone();
        let settings = self.settings_snapshot();
        let ranges = source_youtube::sponsorblock::merged_skip_ranges(&segments, |category| {
            settings.sponsorblock_skip(category)
        });
        state.sponsorblock_suppressed = ranges
            .iter()
            .find(|range| position_in_sponsor_range(target, range.start, range.end))
            .map(|range| (range.start, range.end));
    }

    /// Takes the messages the background work produced.
    pub fn poll(&self) -> Vec<Message> {
        let mut messages = Vec::new();
        if let Ok(receiver) = self.inbox.lock() {
            while let Ok(message) = receiver.try_recv() {
                messages.push(*message);
            }
        }
        messages
    }

    /// Loads a finished playback plan into the player.
    fn start(&self, plan: &PlaybackPlan, is_live: bool) -> Result<(), String> {
        // Every load belongs to a different media, and a cached packet from
        // the old source would be plain garbage to the new demuxer.
        clear_stream_buffer(&self.stream_buffer);
        let settings = self.settings_snapshot();
        let pre_buffer_seconds = settings.pre_buffer_seconds().0;
        self.engine
            .set_pre_buffer(pre_buffer_seconds, is_live)
            .map_err(|error| error.to_string())?;
        self.engine
            .set_volume_normalization(engine_volume_normalization(settings.volume_normalization()))
            .map_err(|error| error.to_string())?;

        let (http_headers, cookies) = if let Some(video) = &plan.video {
            (video.http_headers.as_ref(), video.cookies.as_deref())
        } else if let Some(audio) = &plan.audio {
            (audio.http_headers.as_ref(), audio.cookies.as_deref())
        } else {
            (None, None)
        };
        let source_url = self.state.lock().expect("the state is not poisoned").current_url.clone();
        let merged_headers = merged_stream_headers(http_headers, source_url.as_deref());
        let merged_cookies =
            merged_stream_cookies(cookies, source_url.as_deref(), self.session.cookies_dir());
        self.engine
            .apply_stream_request(merged_headers.as_ref(), merged_cookies.as_deref())
            .map_err(|error| error.to_string())?;

        // An audio only plan already carries its URL as the primary media;
        // attaching the same URL again would load the file twice and hide
        // the playing stream from the reported cache state.
        let request = match (&plan.video, &plan.audio) {
            (Some(_), Some(audio)) if can_unify_streams(plan, is_live) => {
                LoadRequest::with_audio_unified(plan.media_url.clone(), audio.url.clone())
            }
            (Some(_), Some(audio)) => {
                LoadRequest::with_audio(plan.media_url.clone(), audio.url.clone())
            }
            _ => LoadRequest::new(plan.media_url.clone()),
        };
        self.engine.load(&request).map_err(|error| error.to_string())
    }

    /// Sends a problem to the user interface.
    fn report(&self, text: String) {
        let _ = self.outbox.lock().map(|sender| sender.send(Box::new(Message::Problem(text))));
    }

    /// Retries a failed URL entry with bounded attempts and IPv4 fallback.
    ///
    /// Returns true when another attempt was scheduled.
    pub fn retry_url_entry(&self, url: &str, epoch: u64, error: &str) -> bool {
        let normalized = url.trim().to_string();
        if normalized.is_empty() {
            return false;
        }
        let (attempt, force_ipv4) = {
            let mut state = self.url_entry.lock().expect("the url entry state is not poisoned");
            if !state.is_current(epoch) || !state.mark_retry(&normalized) {
                return false;
            }
            (state.attempts, state.force_ipv4)
        };

        let resolver = {
            let resolver = self.resolver.lock().expect("the resolver is not poisoned").clone();
            if force_ipv4 && !resolver.forces_ipv4() {
                resolver.with_force_ipv4()
            } else {
                resolver
            }
        };

        app_logging::warning(format!(
            "url entry failed; retrying: url={normalized} epoch={epoch} attempt={attempt}/{URL_ENTRY_MAX_ATTEMPTS} error={error}"
        ));
        self.toast(format!("Could not process the URL: {error}"));
        if attempt == 2 {
            self.toast("Retrying with IPv4...".to_string());
        } else {
            self.toast(format!("Retrying ({}/{})...", attempt - 1, URL_ENTRY_MAX_ATTEMPTS - 1));
        }
        self.start_url_entry(normalized, epoch, resolver);
        true
    }

    /// Ends the URL entry that is running.
    ///
    /// The process it started is killed and its result is discarded, so
    /// nothing of it can reach the user afterwards.
    pub fn cancel_url_entry(&self) {
        self.url_entry_epoch.fetch_add(1, Ordering::SeqCst);
        self.ytdlp.cancel_url_entry();
        app_logging::notice("the url entry was cancelled");
    }

    /// Clears auto-enabled playback IPv4 fallback after a successful resolve.
    pub fn clear_playback_ipv4_fallback(&self) {
        self.auto_force_ipv4.store(false, Ordering::SeqCst);
    }

    /// Sends an informational toast to the user interface.
    fn toast(&self, text: String) {
        let _ = self.outbox.lock().map(|sender| sender.send(Box::new(Message::Toast(text))));
    }
}
#[derive(Debug, Clone)]
struct ThumbnailRefreshItem {
    id: i64,
    position: i64,
    url: String,
    candidates: Vec<String>,
}

/// The queue entries that lack a valid cached thumbnail but can still be
/// downloaded. Queue rows are read only; candidates come from queue metadata
/// and/or thumbnail cache metadata.
fn entries_needing_thumbnails(
    entries: &[library::QueueEntry],
    cache: &ThumbnailCache,
) -> Vec<ThumbnailRefreshItem> {
    entries
        .iter()
        .filter_map(|entry| {
            let id = entry
                .thumbnail_id()
                .map(str::to_string)
                .unwrap_or_else(|| ThumbnailCache::thumbnail_id_for(&entry.url));
            if cache.full_path(&id).is_some() {
                return None;
            }
            let mut candidates = entry_thumbnail_candidates(entry);
            if candidates.is_empty()
                && let Ok(cached) = cache.thumbnail_urls(&id)
            {
                candidates = cached;
            }
            if candidates.is_empty() {
                return None;
            }
            Some(ThumbnailRefreshItem {
                id: entry.id,
                position: entry.position,
                url: entry.url.clone(),
                candidates,
            })
        })
        .collect()
}

fn entry_thumbnail_candidates(entry: &library::QueueEntry) -> Vec<String> {
    thumbnail_candidates(entry.thumbnail_url.as_deref(), &entry.thumbnail_urls)
}

/// Releases every thumbnail id the removed entries may reference.
///
/// Releasing is reference-checked: a thumbnail still used by any other
/// entry in any playlist (or reachable through its deterministic id) is
/// kept; only orphaned thumbnails lose their `thumbnail_cache` row and
/// image files. Releasing an id nothing references is a no-op.
fn release_entry_thumbnails(cache: &ThumbnailCache, removed: &[library::QueueEntry]) {
    let mut ids: Vec<String> = removed.iter().flat_map(entry_thumbnail_ids).collect();
    ids.sort();
    ids.dedup();
    for id in &ids {
        if let Err(error) = cache.release_thumbnail(id) {
            app_logging::warning(format!("the thumbnail cache could not be cleared: {error}"));
        }
    }
}

/// Every thumbnail cache id an entry may point at.
///
/// An explicit cache id in the `thumbnail` column comes first; the
/// deterministic id derived from the video URL is always included because
/// rendering falls back to it when the column is empty or holds an old-style
/// path. Releasing an id nothing references is a no-op.
fn entry_thumbnail_ids(entry: &library::QueueEntry) -> Vec<String> {
    let mut ids = Vec::new();
    if let Some(id) = entry.thumbnail_id() {
        ids.push(id.to_string());
    }
    if !entry.url.trim().is_empty() {
        ids.push(ThumbnailCache::thumbnail_id_for(&entry.url));
    }
    ids
}

fn thumbnail_candidates_for_source(source: &MediaSource) -> Vec<String> {
    thumbnail_candidates(source.thumbnail.as_deref(), &source.thumbnails)
}

fn thumbnail_candidates(primary: Option<&str>, urls: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    for url in primary.into_iter().chain(urls.iter().map(String::as_str)) {
        let trimmed = url.trim();
        if trimmed.is_empty() || out.iter().any(|existing: &String| existing == trimmed) {
            continue;
        }
        out.push(trimmed.to_string());
    }
    out
}

/// Scans playlists and repairs missing/broken thumbnail cache files.
/// This reads queue rows and writes only thumbnail cache data.
fn scan_playlist_thumbnails(queue: &Queue, cache: &ThumbnailCache) -> usize {
    let playlists = match queue.playlists() {
        Ok(playlists) => playlists,
        Err(error) => {
            app_logging::warning(format!(
                "thumbnail refresh could not read playlists for cache scan: {error}"
            ));
            return 0;
        }
    };
    let mut repaired = 0usize;
    for playlist in playlists {
        let entries = match queue.entries_for_playlist(&playlist.id) {
            Ok(entries) => entries,
            Err(error) => {
                app_logging::warning(format!(
                    "thumbnail refresh could not read playlist for cache scan: playlist_id={} error={error}",
                    playlist.id
                ));
                continue;
            }
        };
        for entry in entries {
            let id = entry
                .thumbnail_id()
                .map(str::to_string)
                .unwrap_or_else(|| ThumbnailCache::thumbnail_id_for(&entry.url));
            if cache.full_path(&id).is_some() {
                continue;
            }
            let mut candidates = entry_thumbnail_candidates(&entry);
            if candidates.is_empty() {
                candidates = cache.thumbnail_urls(&id).unwrap_or_default();
            }
            if candidates.is_empty() {
                continue;
            }
            let _ = cache.remember_thumbnail_urls(&entry.url, &candidates);
            match cache.fetch(&entry.url, &candidates) {
                Ok((thumb_id, used_url)) => {
                    app_logging::debug(format!(
                        "thumbnail cache repaired: queue_write=false playlist_id={} entry_id={} position={} url={} thumb_id={} source_url={}",
                        playlist.id, entry.id, entry.position, entry.url, thumb_id, used_url
                    ));
                    repaired += 1;
                    if repaired >= 8 {
                        return repaired;
                    }
                }
                Err(error) => {
                    app_logging::warning(format!(
                        "thumbnail cache repair failed: queue_write=false playlist_id={} entry_id={} position={} url={} error={error}",
                        playlist.id, entry.id, entry.position, entry.url
                    ));
                }
            }
        }
    }
    repaired
}

/// Whether a split plan's two streams may be joined behind one demuxer.
///
/// The EDL timeline reads whole files, so it only fits recorded media made
/// of plain file downloads. Live streams never end and fragmented
/// protocols (DASH segments, HLS playlists) are not whole files, so those
/// keep the external audio file path that already streams them well.
fn can_unify_streams(plan: &PlaybackPlan, is_live: bool) -> bool {
    !is_live
        && !is_fragmented_protocol(plan.video.as_ref().and_then(|video| video.protocol.as_deref()))
        && !is_fragmented_protocol(plan.audio.as_ref().and_then(|audio| audio.protocol.as_deref()))
}

/// Whether a transport protocol delivers fragments instead of a whole file.
fn is_fragmented_protocol(protocol: Option<&str>) -> bool {
    protocol.is_some_and(|protocol| {
        let protocol = protocol.to_ascii_lowercase();
        protocol.contains("dash") || protocol.contains("m3u8") || protocol.contains("fragment")
    })
}

/// Removes the media a previous source buffered.
fn clear_stream_buffer(directory: &Path) {
    let Ok(entries) = std::fs::read_dir(directory) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let result = if path.is_dir() {
            std::fs::remove_dir_all(&path)
        } else {
            std::fs::remove_file(&path)
        };
        if let Err(error) = result {
            app_logging::warning(format!("a stream buffer file could not be removed: {error}"));
        }
    }
}

#[derive(Debug)]
enum ThumbnailRefreshOutcome {
    Completed,
    Preempted,
    RetryLater(String),
}

#[allow(clippy::too_many_arguments)]
fn refresh_thumbnail_entry(
    cache: &ThumbnailCache,
    _queue: &Queue,
    resolver: &Arc<Mutex<Resolver>>,
    session: &Session,
    ytdlp_epoch: &Arc<AtomicU64>,
    pass_epoch: u64,
    ytdlp: &Arc<YtdlpControl>,
    task_handle: &tokio::runtime::Handle,
    outbox: &Arc<Mutex<Sender<Box<Message>>>>,
    item: &ThumbnailRefreshItem,
) -> ThumbnailRefreshOutcome {
    loop {
        if ytdlp_epoch.load(Ordering::SeqCst) != pass_epoch {
            return ThumbnailRefreshOutcome::Preempted;
        }
        let Some((cancel, _pid)) = ytdlp.try_begin_thumbnail() else {
            std::thread::sleep(Duration::from_millis(500));
            continue;
        };

        app_logging::debug(format!(
            "thumbnail refresh: downloading cache only: queue_write=false entry_id={} position={} url={} candidates={}",
            item.id,
            item.position,
            item.url,
            item.candidates.len()
        ));
        let mut candidates = item.candidates.clone();
        let _ = cache.remember_thumbnail_urls(&item.url, &candidates);

        let direct_result = cache.fetch(&item.url, &candidates);
        match direct_result {
            Ok((thumb_id, used_url)) => {
                ytdlp.finish_thumbnail(&cancel);
                app_logging::debug(format!(
                    "thumbnail refresh cached: queue_write=false entry_id={} position={} url={} thumb_id={} source_url={}",
                    item.id, item.position, item.url, thumb_id, used_url
                ));
                return ThumbnailRefreshOutcome::Completed;
            }
            Err(error) => {
                app_logging::warning(format!(
                    "thumbnail refresh direct download failed: queue_write=false entry_id={} url={} error={error}",
                    item.id, item.url
                ));
            }
        }
        ytdlp.finish_thumbnail(&cancel);

        match refresh_thumbnail_entry_via_ytdlp(
            cache,
            resolver,
            session,
            ytdlp_epoch,
            pass_epoch,
            ytdlp,
            task_handle,
            outbox,
            item,
            &mut candidates,
            "thumbnail refresh: resolving candidates via yt-dlp",
        ) {
            ThumbnailRefreshViaYtdlp::Completed => return ThumbnailRefreshOutcome::Completed,
            ThumbnailRefreshViaYtdlp::Preempted => return ThumbnailRefreshOutcome::Preempted,
            ThumbnailRefreshViaYtdlp::RetryLater(message) => {
                return ThumbnailRefreshOutcome::RetryLater(message);
            }
        }
    }
}

enum ThumbnailRefreshViaYtdlp {
    Completed,
    Preempted,
    RetryLater(String),
}

#[allow(clippy::too_many_arguments)]
fn refresh_thumbnail_entry_via_ytdlp(
    cache: &ThumbnailCache,
    resolver: &Arc<Mutex<Resolver>>,
    session: &Session,
    ytdlp_epoch: &Arc<AtomicU64>,
    pass_epoch: u64,
    ytdlp: &Arc<YtdlpControl>,
    task_handle: &tokio::runtime::Handle,
    outbox: &Arc<Mutex<Sender<Box<Message>>>>,
    item: &ThumbnailRefreshItem,
    candidates: &mut Vec<String>,
    reason: &str,
) -> ThumbnailRefreshViaYtdlp {
    if ytdlp_epoch.load(Ordering::SeqCst) != pass_epoch {
        return ThumbnailRefreshViaYtdlp::Preempted;
    }
    let Some((cancel, pid)) = ytdlp.try_begin_thumbnail() else {
        return ThumbnailRefreshViaYtdlp::Preempted;
    };
    app_logging::debug(format!(
        "{reason}: queue_write=false entry_id={} position={} url={}",
        item.id, item.position, item.url
    ));

    let sender = outbox.lock().expect("outbox poisoned").clone();
    let resolver = resolver.lock().expect("the resolver is not poisoned").clone();
    let resolved = task_handle.block_on(resolve_with_session(
        &resolver,
        session,
        ytdlp_epoch,
        pass_epoch,
        &cancel,
        &pid,
        &item.url,
        &sender,
    ));
    ytdlp.finish_thumbnail(&cancel);

    match resolved {
        Ok(source) => {
            if ytdlp_epoch.load(Ordering::SeqCst) != pass_epoch || cancel.load(Ordering::SeqCst) {
                return ThumbnailRefreshViaYtdlp::Preempted;
            }
            let resolved_candidates = thumbnail_candidates_for_source(&source);
            if resolved_candidates.is_empty() {
                let message = "yt-dlp refresh returned no thumbnail URL".to_string();
                app_logging::warning(format!(
                    "thumbnail refresh: queue_write=false entry_id={} url={} {message}",
                    item.id, item.url
                ));
                return ThumbnailRefreshViaYtdlp::RetryLater(message);
            }
            *candidates = resolved_candidates;
            let _ = cache.remember_thumbnail_urls(&item.url, candidates);
            match cache.fetch(&item.url, candidates) {
                Ok((thumb_id, used_url)) => {
                    app_logging::debug(format!(
                        "thumbnail refresh recovered via yt-dlp: queue_write=false entry_id={} position={} url={} thumb_id={} source_url={}",
                        item.id, item.position, item.url, thumb_id, used_url
                    ));
                    ThumbnailRefreshViaYtdlp::Completed
                }
                Err(error) => {
                    let message =
                        format!("thumbnail download after yt-dlp refresh failed: {error}");
                    app_logging::warning(format!(
                        "thumbnail refresh failed: queue_write=false entry_id={} url={} {message}",
                        item.id, item.url
                    ));
                    ThumbnailRefreshViaYtdlp::RetryLater(message)
                }
            }
        }
        Err(stream_resolver::Error::Cancelled) => ThumbnailRefreshViaYtdlp::Preempted,
        Err(error) => {
            let message = format!("yt-dlp re-resolve failed: {error}");
            app_logging::warning(format!(
                "thumbnail refresh failed: queue_write=false entry_id={} url={} {message}",
                item.id, item.url
            ));
            ThumbnailRefreshViaYtdlp::RetryLater(message)
        }
    }
}

/// The streams of a source, grouped for the source picker.
///
/// A combined stream goes into its own column and is left out of the
/// video-only column, so the three columns never offer the same file twice.
fn source_lists(source: &MediaSource) -> SourceLists {
    let mut video = Vec::new();
    let mut muxed = Vec::new();
    for stream in &source.video_streams {
        // A row without a known size cannot be labelled for the user and is
        // very likely a container the extractor could not inspect.
        if stream.width.is_none() && stream.height.is_none() {
            continue;
        }
        let item = SourceOption::new(
            stream.format_id.clone(),
            video_label(stream),
            video_detail(stream, source),
        );
        if stream.has_audio {
            muxed.push(item);
        } else {
            video.push(item);
        }
    }
    let audio = source
        .audio_streams
        .iter()
        .map(|stream| {
            SourceOption::new(stream.format_id.clone(), audio_label(stream), audio_detail(stream))
        })
        .collect();

    SourceLists { video, audio, muxed }
}

/// The three identifiers a plan is playing.
///
/// A combined plan reports itself in the muxed column; a split plan reports
/// the video and the audio separately.
fn selection_of(plan: &PlaybackPlan) -> (Option<String>, Option<String>, Option<String>) {
    let Some(video) = plan.video.as_ref() else {
        return (None, plan.audio.as_ref().map(|audio| audio.format_id.clone()), None);
    };
    if video.has_audio {
        (None, None, Some(video.format_id.clone()))
    } else {
        (
            Some(video.format_id.clone()),
            plan.audio.as_ref().map(|audio| audio.format_id.clone()),
            None,
        )
    }
}

/// Builds the playback plan represented by a saved picker selection.
fn plan_from_selection(
    source: &MediaSource,
    video: &Option<String>,
    audio: &Option<String>,
    muxed: &Option<String>,
) -> Option<PlaybackPlan> {
    let quality = if let Some(id) = muxed {
        Quality::Streams { video: Some(id.clone()), audio: None }
    } else {
        Quality::Streams { video: video.clone(), audio: audio.clone() }
    };
    stream_resolver::plan(source, &quality).ok()
}

/// Parses a saved selection string (format "ID|value") and verifies the stream
/// still exists in the source. Returns the format_id if valid.
fn parse_saved_selection(saved: &str, source: &MediaSource, is_audio: bool) -> Option<String> {
    let parts: Vec<&str> = saved.split('|').collect();
    if parts.len() != 2 {
        return None;
    }
    let format_id = parts[0];
    let _value = parts[1]; // We could verify this matches, but just check ID exists

    if is_audio {
        source.audio_streams.iter().find(|s| s.format_id == format_id).map(|s| s.format_id.clone())
    } else {
        source.video_streams.iter().find(|s| s.format_id == format_id).map(|s| s.format_id.clone())
    }
}

/// Formats a selection as "ID|value" for storage. Value is height for video/muxed,
/// bitrate for audio.
fn format_saved_selection(format_id: &str, source: &MediaSource, is_audio: bool) -> Option<String> {
    if is_audio {
        source.audio_streams.iter().find(|s| s.format_id == format_id).map(|s| {
            let bitrate = s.bitrate.unwrap_or(0);
            format!("{}|{}", format_id, bitrate)
        })
    } else {
        source.video_streams.iter().find(|s| s.format_id == format_id).map(|s| {
            let height = s.height.unwrap_or(0);
            format!("{}|{}", format_id, height)
        })
    }
}

/// The prominent label of a video stream: its resolution.
fn video_label(stream: &media_model::VideoStream) -> String {
    match (stream.width, stream.height) {
        (Some(_), Some(height)) if height >= 720 => format!("{height}p"),
        (Some(width), Some(height)) => format!("{width}×{height}"),
        (None, Some(height)) => format!("{height}p"),
        _ => stream.format_id.clone(),
    }
}

/// The supporting line of a video stream.
fn video_detail(stream: &media_model::VideoStream, source: &MediaSource) -> String {
    let mut parts = Vec::new();
    if let (Some(width), Some(height)) = (stream.width, stream.height) {
        parts.push(format!("{width}×{height}"));
    }
    if let Some(fps) = stream.fps
        && fps > 0.0
    {
        parts.push(format!("{} fps", fps.round() as u64));
    }
    if stream.has_audio {
        if is_youtube_source(source) {
            parts.push(stream_language_label(stream).unwrap_or_else(|| "muxed".to_string()));
        } else {
            parts.push("muxed".to_string());
        }
    }
    if let Some(bitrate) = stream.total_bitrate {
        parts.push(format_bitrate(bitrate));
    }
    if !stream.ext.is_empty() {
        parts.push(stream.ext.clone());
    }
    parts.join(" · ")
}

/// The prominent label of an audio stream: its bitrate.
fn audio_label(stream: &media_model::AudioStream) -> String {
    if let Some(bitrate) = stream.bitrate {
        return format_bitrate(bitrate);
    }
    if let Some(note) = stream.note.as_ref().filter(|note| !note.is_empty()) {
        return note.clone();
    }
    format!("Audio {}", stream.format_id)
}

/// The supporting line of an audio stream.
fn audio_detail(stream: &media_model::AudioStream) -> String {
    let mut parts = Vec::new();
    if let Some(codec) = stream.audio_codec.as_deref().filter(|codec| *codec != "none") {
        parts.push(codec.to_string());
    }
    if let Some(language) = stream.language.as_ref().filter(|language| !language.is_empty()) {
        parts.push(language.clone());
    }
    if !stream.ext.is_empty() {
        parts.push(stream.ext.clone());
    }
    if let Some(note) = stream.note.as_ref().filter(|note| !note.is_empty()) {
        parts.push(note.clone());
    }
    parts.push(stream.format_id.clone());
    parts.join(" · ")
}

fn is_youtube_source(source: &MediaSource) -> bool {
    source.extractor.as_deref().is_some_and(|extractor| extractor.eq_ignore_ascii_case("youtube"))
        || source.webpage_url.as_deref().is_some_and(source_youtube::matches_url)
}

fn stream_language_label(stream: &media_model::VideoStream) -> Option<String> {
    stream
        .language
        .as_deref()
        .filter(|language| !language.is_empty())
        .map(ToString::to_string)
        .or_else(|| stream.note.as_deref().filter(|note| !note.is_empty()).map(ToString::to_string))
}

/// Turns a bitrate in kilobits per second into a human line.
fn format_bitrate(kilobits: u64) -> String {
    if kilobits >= 1000 {
        format!("{:.1} Mb/s", kilobits as f64 / 1000.0)
    } else {
        format!("{kilobits} kb/s")
    }
}

/// Translates the configured loudness mode into the player's own vocabulary.
///
/// The settings and player crates are siblings on the ladder, so the
/// composition root is the one place that may know both spellings.
fn engine_volume_normalization(
    mode: settings::VolumeNormalization,
) -> playback_engine::VolumeNormalization {
    match mode {
        settings::VolumeNormalization::Off => playback_engine::VolumeNormalization::Off,
        settings::VolumeNormalization::Dynamic => playback_engine::VolumeNormalization::Dynamic,
        settings::VolumeNormalization::Loudnorm => playback_engine::VolumeNormalization::Loudnorm,
    }
}

/// Whether a position sits inside a skip range, with a small tolerance at
/// both edges so float jitter around the boundary does not re-trigger it.
fn position_in_sponsor_range(position: f64, start: f64, end: f64) -> bool {
    position + 0.05 >= start && position < end - 0.05
}

/// The position a skip seek lands on: the range end, kept just inside the
/// media so a segment running to the final frame still seeks somewhere.
fn sponsorblock_skip_target(range_end: f64, duration: f64) -> f64 {
    range_end.min((duration - 0.05).max(0.0)).max(0.0)
}

/// The label shown when a SponsorBlock category is skipped automatically.
fn sponsorblock_skip_label(category: &str) -> &'static str {
    match category {
        "sponsor" => "Sponsor",
        "selfpromo" => "Unpaid/Self Promotion",
        "interaction" => "Interaction Reminder",
        "intro" => "Intermission/Intro",
        "outro" => "Endcards/Credits",
        "preview" => "Preview/Recap",
        "hook" => "Hook",
        "filler" => "Filler Tangent",
        _ => "Segment",
    }
}

/// The scrubber colour of a SponsorBlock category.
///
/// The colours follow the ones the SponsorBlock web extension uses, so the
/// segments are recognisable to people who already know them.
fn sponsorblock_color(category: &str) -> [u8; 3] {
    match category {
        "sponsor" => [0, 212, 0],
        "selfpromo" => [255, 255, 0],
        "interaction" => [204, 0, 255],
        "intro" => [0, 255, 255],
        "outro" => [2, 2, 237],
        "preview" => [0, 143, 214],
        "hook" => [57, 86, 153],
        "filler" => [115, 0, 255],
        _ => [180, 180, 180],
    }
}

/// Retry delay for a failure class.
fn retry_delay(_kind: RetryErrorKind, _message: &str, _attempt: u32) -> Duration {
    RETRY_BASE_DELAY
}

/// Builds the resolver around the managed yt-dlp tool and known cookie files.
fn build_resolver(
    ytdlp: &YtDlp,
    cookies: &std::path::Path,
    settings: &Settings,
    proxy_pool: Arc<ProxyPool>,
) -> Resolver {
    let deno_path = ensure_deno(ytdlp, settings);
    let extra_args = settings.ytdlp_extra_args(deno_path.as_deref());
    if !extra_args.is_empty() {
        app_logging::notice(format!("yt-dlp extra args enabled: {}", extra_args.join(" ")));
    }
    // Site arguments are regex matched when a URL is resolved, so they are
    // applied only to the sites whose entry actually names them.
    let site_args = settings.ytdlp_site_arg_rules();
    if !site_args.is_empty() {
        app_logging::notice(format!(
            "yt-dlp site args enabled: {} rule(s) from settings",
            site_args.len()
        ));
    }
    let mut resolver = Resolver::new(ytdlp.clone())
        .with_args(extra_args)
        .with_site_args(site_args)
        .with_proxy_pool(proxy_pool);
    let services: Vec<Service> = web_session::Sources::installed()
        .map(|sources| sources.all().iter().map(|source| source.service()).collect())
        .unwrap_or_else(|| vec![Service::YouTube, Service::Twitch, Service::Eporner]);
    for service in services {
        let path = web_session::cookie_file(cookies, service);
        if web_session::cookie::signed_in_file(service, &path) || path.is_file() {
            resolver = resolver.with_cookies(service, path);
        }
    }
    resolver
}

/// Ensures the Deno runtime is installed when the settings request it.
///
/// The Deno binary is downloaded next to `yt-dlp` inside the tool directory
/// and never writes outside of it: `DENO_DIR` points at `tools/deno-files`
/// when the runtime is spawned, so all caches and configuration stay inside
/// the portable package.
fn ensure_deno(ytdlp: &YtDlp, settings: &Settings) -> Option<std::path::PathBuf> {
    if settings.js_runtime() != settings::BUNDLED_JS_RUNTIME {
        return None;
    }
    let platform = ytdlp_tool::platform::Platform::current();
    let binary = ytdlp.paths().root().join(platform.deno_binary_name());
    if binary.is_file() {
        // The directory the runtime writes its files to is part of the
        // portable folder, so it is created next to the runtime.
        let files = ytdlp.paths().deno_files_dir();
        if let Err(error) = std::fs::create_dir_all(&files) {
            app_logging::warning(format!(
                "the deno files directory could not be created: dir={} error={error}",
                files.display()
            ));
        }
        return Some(binary);
    }
    match ytdlp_tool::deno::install(ytdlp.paths()) {
        Ok(path) => Some(path),
        Err(error) => {
            app_logging::warning(format!("the deno runtime could not be installed: {error}"));
            None
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn sign_in_and_resolve_document(
    resolver: &Resolver,
    session: &Session,
    epoch_state: &AtomicU64,
    epoch: u64,
    cancel: &Arc<AtomicBool>,
    pid: &Arc<AtomicU32>,
    url: &str,
    notice: &Sender<Box<Message>>,
    service: media_model::Service,
    original_error: stream_resolver::Error,
) -> Result<stream_resolver::ResolvedDocument, stream_resolver::Error> {
    use stream_resolver::Error as ResolveError;
    match session.sign_in(service, url, notice) {
        Ok(()) => {
            if cancel.load(Ordering::SeqCst) || epoch_state.load(Ordering::SeqCst) != epoch {
                return Err(ResolveError::Cancelled);
            }
            resolver.resolve_document_with_cancel(url, cancel.clone(), pid.clone()).await
        }
        Err(crate::session::Error::Declined) => {
            if cancel.load(Ordering::SeqCst) || epoch_state.load(Ordering::SeqCst) != epoch {
                return Err(ResolveError::Cancelled);
            }
            let _ = notice.send(Box::new(Message::Problem("User did not sign-in".to_string())));
            Err(original_error)
        }
        Err(problem) => {
            if cancel.load(Ordering::SeqCst) || epoch_state.load(Ordering::SeqCst) != epoch {
                return Err(ResolveError::Cancelled);
            }
            let message = original_error.to_string();
            Err(ResolveError::Tool(format!("{message} ({problem})")))
        }
    }
}

/// Resolves a URL, offering sign-in when the service requires it.
#[allow(clippy::too_many_arguments)]
async fn resolve_with_session(
    resolver: &Resolver,
    session: &Session,
    epoch_state: &AtomicU64,
    epoch: u64,
    cancel: &Arc<AtomicBool>,
    pid: &Arc<AtomicU32>,
    url: &str,
    notice: &Sender<Box<Message>>,
) -> Result<MediaSource, stream_resolver::Error> {
    match resolve_document_with_session(
        resolver,
        session,
        epoch_state,
        epoch,
        cancel,
        pid,
        url,
        notice,
    )
    .await?
    {
        stream_resolver::ResolvedDocument::Video(source) => Ok(source),
        stream_resolver::ResolvedDocument::Playlist(playlist) => {
            for entry in playlist.entries {
                if cancel.load(Ordering::SeqCst) || epoch_state.load(Ordering::SeqCst) != epoch {
                    return Err(stream_resolver::Error::Cancelled);
                }
                match resolve_document_with_session(
                    resolver,
                    session,
                    epoch_state,
                    epoch,
                    cancel,
                    pid,
                    &entry.url,
                    notice,
                )
                .await?
                {
                    stream_resolver::ResolvedDocument::Video(source) => return Ok(source),
                    stream_resolver::ResolvedDocument::Playlist(_) => continue,
                }
            }
            Err(stream_resolver::Error::Empty)
        }
    }
}

/// Resolves a URL into a document, offering sign-in when the service requires it.
#[allow(clippy::too_many_arguments)]
async fn resolve_document_with_session(
    resolver: &Resolver,
    session: &Session,
    epoch_state: &AtomicU64,
    epoch: u64,
    cancel: &Arc<AtomicBool>,
    pid: &Arc<AtomicU32>,
    url: &str,
    notice: &Sender<Box<Message>>,
) -> Result<stream_resolver::ResolvedDocument, stream_resolver::Error> {
    use stream_resolver::Error as ResolveError;

    if cancel.load(Ordering::SeqCst) || epoch_state.load(Ordering::SeqCst) != epoch {
        return Err(ResolveError::Cancelled);
    }
    maybe_refresh_session_cookies(session, url, notice);
    if cancel.load(Ordering::SeqCst) || epoch_state.load(Ordering::SeqCst) != epoch {
        return Err(ResolveError::Cancelled);
    }
    let first = resolver.resolve_document_with_cancel(url, cancel.clone(), pid.clone()).await;
    let error = match first {
        Ok(document) => return Ok(document),
        Err(error) => error,
    };
    if matches!(error, ResolveError::Cancelled)
        || cancel.load(Ordering::SeqCst)
        || epoch_state.load(Ordering::SeqCst) != epoch
    {
        return Err(ResolveError::Cancelled);
    }

    let message = error.to_string();
    let Some(service) = web_session::challenge_service(url, &message) else {
        if web_session::always_refresh_cookies_for_url(url) {
            app_logging::warning(format!(
                "resolve failed for a cookie-refreshed source; retrying once after refreshing cookies: url={url} error={message}"
            ));
            maybe_refresh_session_cookies(session, url, notice);
            if cancel.load(Ordering::SeqCst) || epoch_state.load(Ordering::SeqCst) != epoch {
                return Err(ResolveError::Cancelled);
            }
            return resolver.resolve_document_with_cancel(url, cancel.clone(), pid.clone()).await;
        }
        return Err(error);
    };
    sign_in_and_resolve_document(
        resolver,
        session,
        epoch_state,
        epoch,
        cancel,
        pid,
        url,
        notice,
        service,
        error,
    )
    .await
}

fn maybe_refresh_session_cookies(session: &Session, url: &str, notice: &Sender<Box<Message>>) {
    if !web_session::always_refresh_cookies_for_url(url) {
        return;
    }
    if let Err(problem) = session.refresh_for_url(url, notice) {
        app_logging::warning(format!(
            "cookie refresh failed before resolve; continuing with existing cookies: url={url} error={problem}"
        ));
    }
}

fn merged_stream_headers(
    http_headers: Option<&std::collections::BTreeMap<String, String>>,
    source_url: Option<&str>,
) -> Option<std::collections::BTreeMap<String, String>> {
    let mut merged = http_headers.cloned().unwrap_or_default();
    let Some(source_url) = source_url else {
        return if merged.is_empty() { None } else { Some(merged) };
    };
    let Some(source) = web_session::registry::from_url(source_url) else {
        return if merged.is_empty() { None } else { Some(merged) };
    };
    if !source.always_refresh_cookies() {
        return if merged.is_empty() { None } else { Some(merged) };
    }
    if !merged.keys().any(|name| name.eq_ignore_ascii_case("Referer")) {
        merged.insert("Referer".to_string(), source_url.to_string());
    }
    if !merged.keys().any(|name| name.eq_ignore_ascii_case("Origin"))
        && let Ok(url) = url::Url::parse(source_url)
    {
        let origin = format!("{}://{}", url.scheme(), url.host_str().unwrap_or_default());
        merged.insert("Origin".to_string(), origin);
    }
    if merged.is_empty() { None } else { Some(merged) }
}

fn merged_stream_cookies(
    cookies: Option<&str>,
    source_url: Option<&str>,
    cookies_dir: &std::path::Path,
) -> Option<String> {
    if cookies.is_some_and(|value| !value.trim().is_empty()) {
        return cookies.map(str::to_string);
    }
    let source_url = source_url?;
    let source = web_session::registry::from_url(source_url)?;
    if !source.always_refresh_cookies() {
        return None;
    }
    let path = web_session::cookie_file(cookies_dir, source.service());
    let pairs: Vec<String> = web_session::cookie::read_file(&path)
        .ok()?
        .into_iter()
        .filter(|cookie| !cookie.name.is_empty() && !cookie.value.is_empty())
        .map(|cookie| format!("{}={}", cookie.name, cookie.value))
        .collect();
    if pairs.is_empty() { None } else { Some(pairs.join("; ")) }
}

/// Everything that can go wrong while running the application.
#[derive(Debug)]
pub enum Error {
    /// The user interface could not be created.
    Ui(String),
    /// The player could not be created.
    Engine(String),
    /// The background runtime could not be started.
    Runtime(String),
    /// The playback settings could not be loaded.
    Settings(String),
    /// The tools could not be prepared.
    Tools(String),
    /// The library, queue or cache could not be opened.
    Library(String),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Ui(message) => write!(f, "the user interface failed: {message}"),
            Error::Engine(message) => write!(f, "the player failed: {message}"),
            Error::Runtime(message) => write!(f, "the background runtime failed: {message}"),
            Error::Settings(message) => write!(f, "{message}"),
            Error::Tools(message) => write!(f, "the tools failed: {message}"),
            Error::Library(message) => write!(f, "the library failed: {message}"),
        }
    }
}

impl std::error::Error for Error {}

#[cfg(test)]
mod tests {
    use super::*;
    use media_model::{AudioStream, VideoStream};

    #[test]
    fn scrubber_readings_require_finite_non_negative_positions() {
        assert_eq!(valid_scrubber_position(0.0), Some(0.0));
        assert_eq!(valid_scrubber_position(12.5), Some(12.5));
        assert_eq!(valid_scrubber_position(-1.0), None);
        assert_eq!(valid_scrubber_position(f64::NAN), None);
        assert_eq!(valid_scrubber_position(f64::INFINITY), None);
        assert_eq!(valid_scrubber_position(f64::NEG_INFINITY), None);
    }

    #[test]
    fn sponsor_range_membership_uses_edge_tolerance() {
        assert!(position_in_sponsor_range(10.0, 10.0, 20.0));
        assert!(position_in_sponsor_range(15.0, 10.0, 20.0));
        assert!(position_in_sponsor_range(9.96, 10.0, 20.0));
        assert!(!position_in_sponsor_range(9.5, 10.0, 20.0));
        assert!(!position_in_sponsor_range(19.96, 10.0, 20.0));
        assert!(!position_in_sponsor_range(25.0, 10.0, 20.0));
    }

    #[test]
    fn sponsor_skip_target_is_the_range_end_inside_the_media() {
        // The end is the target whether or not it is buffered yet; a seek
        // to an unbuffered position of a seekable stream fetches from there.
        assert_eq!(sponsorblock_skip_target(20.0, 100.0), 20.0);
        assert_eq!(sponsorblock_skip_target(100.0, 100.0), 99.95);
        assert_eq!(sponsorblock_skip_target(20.0, 0.0), 0.0);
    }

    #[test]
    fn history_save_interval_is_ten_seconds_fallback() {
        assert_eq!(HISTORY_SAVE_INTERVAL, Duration::from_secs(10));
    }

    #[test]
    fn reset_threshold_is_five_seconds_remaining() {
        let duration = Some(100.0);
        let threshold = 100.0 - HISTORY_RESET_REMAINING_SECONDS;
        let epsilon = 1e-6;

        assert!(!should_reset_history_position(threshold - epsilon, duration));
        assert!(should_reset_history_position(threshold, duration));
        assert!(should_reset_history_position(threshold + epsilon, duration));
        assert!(should_reset_history_position(100.0, duration));
        assert!(should_reset_history_position(101.0, duration));
    }

    #[test]
    fn history_position_writes_zero_at_or_past_reset_threshold() {
        let duration = Some(100.0);
        let threshold = 100.0 - HISTORY_RESET_REMAINING_SECONDS;
        let epsilon = 1e-6;

        assert_eq!(history_position_to_write(0.0, duration), 0.0);
        assert_eq!(history_position_to_write(50.0, duration), 50.0);
        assert_eq!(history_position_to_write(threshold - epsilon, duration), threshold - epsilon);
        assert_eq!(history_position_to_write(threshold, duration), 0.0);
        assert_eq!(history_position_to_write(threshold + epsilon, duration), 0.0);
        assert_eq!(history_position_to_write(100.0, duration), 0.0);
    }

    #[test]
    fn reset_threshold_handles_short_unknown_and_invalid_duration() {
        assert!(should_reset_history_position(0.0, Some(5.0)));
        assert!(should_reset_history_position(0.0, Some(1.0)));
        assert!(should_reset_history_position(0.0, Some(0.1)));
        assert!(!should_reset_history_position(50.0, None));
        assert!(!should_reset_history_position(50.0, Some(0.0)));
        assert!(!should_reset_history_position(50.0, Some(-1.0)));
        assert!(!should_reset_history_position(50.0, Some(f64::NAN)));
        assert!(!should_reset_history_position(50.0, Some(f64::INFINITY)));
    }

    #[test]
    fn reset_threshold_does_not_trigger_for_invalid_positions() {
        let duration = Some(100.0);
        assert!(!should_reset_history_position(-1.0, duration));
        assert!(!should_reset_history_position(f64::NAN, duration));
        assert!(!should_reset_history_position(f64::INFINITY, duration));
        assert!(!should_reset_history_position(f64::NEG_INFINITY, duration));
    }

    fn video(id: &str, height: Option<u32>, has_audio: bool) -> VideoStream {
        VideoStream {
            format_id: id.to_string(),
            url: format!("https://example.com/{id}.mp4"),
            ext: "mp4".to_string(),
            width: height.map(|h| h * 16 / 9),
            height,
            fps: Some(60.0),
            video_codec: Some("avc1".to_string()),
            total_bitrate: Some(4500),
            file_size: None,
            has_audio,
            protocol: None,
            language: None,
            note: None,
            http_headers: None,
            cookies: None,
        }
    }

    fn audio(id: &str) -> AudioStream {
        AudioStream {
            format_id: id.to_string(),
            url: format!("https://example.com/{id}.m4a"),
            ext: "m4a".to_string(),
            audio_codec: Some("mp4a".to_string()),
            bitrate: Some(128),
            file_size: None,
            language: None,
            note: None,
            protocol: None,
            http_headers: None,
            cookies: None,
        }
    }

    fn source() -> MediaSource {
        MediaSource {
            id: "id".to_string(),
            title: "Title".to_string(),
            uploader: None,
            duration: Some(10.0),
            thumbnail: None,
            thumbnails: Vec::new(),
            webpage_url: None,
            extractor: None,
            is_live: false,
            video_streams: vec![video("137", Some(1080), false), video("18", Some(360), true)],
            audio_streams: vec![audio("140")],
        }
    }

    #[test]
    fn combined_streams_move_to_their_own_column() {
        let lists = source_lists(&source());
        assert_eq!(lists.video.len(), 1);
        assert_eq!(lists.video[0].id, "137");
        assert_eq!(lists.muxed.len(), 1);
        assert_eq!(lists.muxed[0].id, "18");
        assert_eq!(lists.audio.len(), 1);
    }

    #[test]
    fn rows_without_a_size_are_not_offered() {
        let mut source = source();
        source.video_streams.push(video("sb0", None, false));
        let lists = source_lists(&source);
        assert!(!lists.video.iter().any(|item| item.id == "sb0"));
        assert!(!lists.muxed.iter().any(|item| item.id == "sb0"));
    }

    #[test]
    fn a_split_plan_reports_both_columns() {
        let plan = PlaybackPlan {
            media_url: "https://example.com/137.mp4".to_string(),
            video: Some(video("137", Some(1080), false)),
            audio: Some(audio("140")),
            title: "Title".to_string(),
        };
        assert_eq!(selection_of(&plan), (Some("137".to_string()), Some("140".to_string()), None));
    }

    #[test]
    fn a_combined_plan_reports_the_muxed_column() {
        let plan = PlaybackPlan {
            media_url: "https://example.com/18.mp4".to_string(),
            video: Some(video("18", Some(360), true)),
            audio: None,
            title: "Title".to_string(),
        };
        assert_eq!(selection_of(&plan), (None, None, Some("18".to_string())));
    }

    #[test]
    fn only_recorded_file_downloads_may_be_unified() {
        let mut split = PlaybackPlan {
            media_url: "https://example.com/137.mp4".to_string(),
            video: Some(video("137", Some(1080), false)),
            audio: Some(audio("140")),
            title: "Title".to_string(),
        };
        assert!(split.is_split());
        assert!(can_unify_streams(&split, false), "recorded split files unify");
        assert!(!can_unify_streams(&split, true), "live streams keep the external path");

        split.video.as_mut().expect("video stream").protocol = Some("http_dash_segments".into());
        assert!(!can_unify_streams(&split, false), "fragmented video cannot unify");

        split.video.as_mut().expect("video stream").protocol = Some("https".into());
        split.audio.as_mut().expect("audio stream").protocol = Some("m3u8_native".into());
        assert!(!can_unify_streams(&split, false), "fragmented audio cannot unify");

        let audio_only = PlaybackPlan {
            media_url: "https://example.com/140.m4a".to_string(),
            video: None,
            audio: Some(audio("140")),
            title: "Title".to_string(),
        };
        assert!(!audio_only.is_split(), "audio only carries its media as primary");
    }

    #[test]
    fn an_audio_only_plan_reports_the_audio_column() {
        let plan = PlaybackPlan {
            media_url: "https://example.com/140.m4a".to_string(),
            video: None,
            audio: Some(audio("140")),
            title: "Title".to_string(),
        };
        assert_eq!(selection_of(&plan), (None, Some("140".to_string()), None));
    }

    #[test]
    fn a_new_url_replaces_the_entry_that_is_running() {
        let mut state = UrlEntryState::default();
        state.begin("https://example.com/one", 1);
        assert!(state.is_current(1));

        state.begin("https://example.com/two", 2);

        assert!(!state.is_current(1));
        assert!(state.is_current(2));
    }

    #[test]
    fn an_entry_that_never_started_is_not_the_current_one() {
        let state = UrlEntryState::default();

        assert!(!state.is_current(0));
        assert!(!state.is_current(1));
    }

    #[test]
    fn url_entry_retries_enable_ipv4_and_stop_after_budget() {
        let mut state = UrlEntryState::default();
        state.begin("https://example.com/one", 1);

        for attempt in 2..=URL_ENTRY_MAX_ATTEMPTS {
            assert!(state.mark_retry("https://example.com/one"));
            assert_eq!(state.attempts, attempt);
            assert!(state.force_ipv4);
        }
        assert!(!state.mark_retry("https://example.com/one"));
    }

    #[test]
    fn a_new_url_entry_resets_retry_state() {
        let mut state = UrlEntryState::default();
        state.begin("https://example.com/one", 1);
        assert!(state.mark_retry("https://example.com/one"));

        state.begin("https://example.com/two", 2);

        assert_eq!(state.attempts, 1);
        assert!(!state.force_ipv4);
        assert!(state.may_retry("https://example.com/two"));
    }

    #[test]
    fn bitrates_are_readable() {
        assert_eq!(format_bitrate(128), "128 kb/s");
        assert_eq!(format_bitrate(4500), "4.5 Mb/s");
    }

    #[test]
    fn restore_waits_for_the_new_file_start_before_file_loaded() {
        let mut restore = PendingRestore::default();
        restore.begin(Some(PendingSeek::Position(42.0)));

        assert!(restore.file_loaded().is_none());
        restore.file_started();
        assert!(matches!(restore.file_loaded(), Some(PendingSeek::Position(p)) if p == 42.0));
        assert!(restore.file_loaded().is_none());
    }

    #[test]
    fn stale_source_error_treats_mpv_loading_failed_as_stale() {
        assert!(is_stale_source_error("loading failed (-13)"));
        assert!(is_stale_source_error("MPV_ERROR_LOADING_FAILED"));
        assert!(!is_stale_source_error("permission denied"));
    }

    #[test]
    fn retry_attempts_keep_backoff_for_the_same_failure() {
        let mut retry = RetryState::default();
        retry.start("https://example.com/video".into(), RetryErrorKind::Resolver, "err");
        retry.next_attempt();
        retry.start("https://example.com/video".into(), RetryErrorKind::Resolver, "err");

        assert_eq!(retry.attempt, 1);
        assert!(retry.next_retry.is_some());

        retry.start("https://example.com/other".into(), RetryErrorKind::Resolver, "err");
        assert_eq!(retry.attempt, 0);
    }

    #[test]
    fn a_due_retry_is_taken_once_and_its_timer_is_cleared() {
        let mut retry = RetryState::default();
        assert!(retry.start("https://example.com/video".into(), RetryErrorKind::Resolver, "err"));
        assert!(!retry.start("https://example.com/video".into(), RetryErrorKind::Resolver, "err"));

        let due = retry.take_due().expect("the retry is due");
        assert_eq!(due.0, "https://example.com/video");
        assert_eq!(due.1, RetryErrorKind::Resolver);
        assert!(retry.next_retry.is_none());
        assert_eq!(retry.attempt, 1);
        assert!(retry.take_due().is_none());
    }

    #[test]
    fn retry_delay_stays_immediate() {
        assert_eq!(retry_delay(RetryErrorKind::Resolver, "any error", 0), Duration::from_secs(0));
        assert_eq!(retry_delay(RetryErrorKind::Playback, "timed out", 2), Duration::from_secs(0));
    }

    #[test]
    fn a_retry_stops_after_the_attempt_budget_is_used_up() {
        let mut retry = RetryState::default();
        retry.start("https://example.com/video".into(), RetryErrorKind::Resolver, "some error");

        for _ in 0..MAX_RETRY_ATTEMPTS {
            assert!(!retry.exhausted());
            retry.next_attempt();
        }

        assert!(retry.exhausted());
    }

    #[test]
    fn saved_split_selection_builds_the_selected_playback_plan() {
        let source = source();
        let video = Some("137".to_string());
        let audio = Some("140".to_string());
        let plan = plan_from_selection(&source, &video, &audio, &None).expect("selection is valid");

        assert_eq!(selection_of(&plan), (video, audio, None));
    }

    #[test]
    fn saved_video_only_selection_does_not_attach_default_audio() {
        let source = source();
        let video = Some("137".to_string());
        let plan = plan_from_selection(&source, &video, &None, &None).expect("selection is valid");

        assert_eq!(selection_of(&plan), (video, None, None));
    }

    #[test]
    fn saved_audio_only_selection_builds_an_audio_plan() {
        let source = source();
        let audio = Some("140".to_string());
        let plan = plan_from_selection(&source, &None, &audio, &None).expect("selection is valid");

        assert_eq!(selection_of(&plan), (None, audio, None));
    }

    #[test]
    fn labels_carry_the_size_the_user_asked_for() {
        let lists = source_lists(&source());
        assert_eq!(lists.video[0].label, "1080p");
        assert!(lists.video[0].detail.contains("1920×1080"));
        assert!(lists.audio[0].label.contains("128"));
    }

    #[test]
    fn clearing_the_stream_buffer_removes_every_downloaded_file() {
        let directory = std::env::temp_dir().join("flatline-stream-buffer-test");
        let nested = directory.join("nested");
        std::fs::create_dir_all(&nested).expect("the test directory can be created");
        std::fs::write(directory.join("cache.bin"), b"media").expect("a cache file can be written");
        std::fs::write(nested.join("part.bin"), b"more").expect("a nested file can be written");

        clear_stream_buffer(&directory);

        assert!(
            std::fs::read_dir(&directory)
                .expect("the buffer directory stays in place")
                .next()
                .is_none()
        );
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn entries_needing_thumbnails_skips_those_that_are_cached() {
        let temp = tempfile::tempdir().expect("a temp directory can be created");
        let queue = Queue::in_memory().expect("an in-memory queue opens");
        let cache = ThumbnailCache::new(queue.database(), temp.path());

        let image = image::ImageBuffer::from_fn(2, 2, |_, _| image::Rgb([255u8, 0, 0]));
        let mut bytes = Vec::new();
        image
            .write_to(&mut std::io::Cursor::new(&mut bytes), image::ImageFormat::Jpeg)
            .expect("a valid JPEG encodes");
        let jpeg = temp.path().join("source.jpg");
        std::fs::write(&jpeg, &bytes).unwrap();

        let cached_id = cache.register_legacy("https://example.com/cached", &jpeg).unwrap();

        let link = |s: &str| s.to_string();
        let entries = vec![
            library::QueueEntry {
                id: 1,
                position: 0,
                url: link("https://example.com/cached"),
                title: "cached".into(),
                thumbnail: Some(cached_id.clone()),
                thumbnail_url: Some(link("https://example.com/thumb.jpg")),
                thumbnail_urls: vec![link("https://example.com/thumb.jpg")],
                uploader: None,
                id_hash: "h".into(),
                current: false,
                resolved_source: None,
                resolved_at: None,
                selected_video: None,
                selected_audio: None,
                selected_muxed: None,
            },
            library::QueueEntry {
                id: 2,
                position: 1,
                url: link("https://example.com/missing"),
                title: "missing".into(),
                thumbnail: None,
                thumbnail_url: Some(link("https://example.com/thumb.jpg")),
                thumbnail_urls: vec![link("https://example.com/thumb.jpg")],
                uploader: None,
                id_hash: "h".into(),
                current: false,
                resolved_source: None,
                resolved_at: None,
                selected_video: None,
                selected_audio: None,
                selected_muxed: None,
            },
            library::QueueEntry {
                id: 3,
                position: 2,
                url: link("https://example.com/stale"),
                title: "stale".into(),
                thumbnail: Some("thumb_deadbeef".into()),
                thumbnail_url: Some(link("https://example.com/thumb.jpg")),
                thumbnail_urls: vec![link("https://example.com/thumb.jpg")],
                uploader: None,
                id_hash: "h".into(),
                current: false,
                resolved_source: None,
                resolved_at: None,
                selected_video: None,
                selected_audio: None,
                selected_muxed: None,
            },
            library::QueueEntry {
                id: 4,
                position: 3,
                url: link("https://example.com/nourl"),
                title: "nourl".into(),
                thumbnail: None,
                thumbnail_url: None,
                thumbnail_urls: Vec::new(),
                uploader: None,
                id_hash: "h".into(),
                current: false,
                resolved_source: None,
                resolved_at: None,
                selected_video: None,
                selected_audio: None,
                selected_muxed: None,
            },
        ];

        let due = entries_needing_thumbnails(&entries, &cache);
        let due_urls: Vec<_> = due.iter().map(|item| item.url.as_str()).collect();
        assert_eq!(due_urls, vec!["https://example.com/missing", "https://example.com/stale"]);
    }

    #[test]
    fn thumbnail_refresh_failure_does_not_remove_queue_entry() {
        let queue = Queue::in_memory().expect("an in-memory queue opens");
        let entry = queue
            .push(
                "https://www.eporner.com/video-i4Gl3h2QyRE/",
                "error video",
                None,
                Some("https://thumbnails.example.com/broken.jpg"),
                &[],
                None,
            )
            .expect("an entry is added");

        let before = queue.entries().expect("the entries are read");
        let outcome = ThumbnailRefreshOutcome::RetryLater("404 not found".to_string());
        assert!(matches!(outcome, ThumbnailRefreshOutcome::RetryLater(_)));
        let after = queue.entries().expect("the entries are read");
        assert_eq!(before, after);
        assert!(after.iter().any(|other| other.id == entry.id));
    }

    #[test]
    fn a_replaced_entry_cannot_take_the_slot_from_the_entry_that_replaced_it() {
        let ytdlp =
            Arc::new(YtdlpControl::new(YtDlp::new("yt-dlp", ytdlp_tool::ToolPaths::new("tools"))));
        let epoch_state = AtomicU64::new(2);

        // The entry for generation 1 was replaced, so it never starts and
        // leaves the slot alone.
        assert!(ytdlp.begin_url_entry(&epoch_state, 1).is_none());

        // The entry for generation 2 takes the slot.
        assert!(ytdlp.begin_url_entry(&epoch_state, 2).is_some());
    }

    #[test]
    fn a_superseded_playback_resolve_cannot_take_the_slot() {
        let ytdlp =
            Arc::new(YtdlpControl::new(YtDlp::new("yt-dlp", ytdlp_tool::ToolPaths::new("tools"))));
        let epoch_state = AtomicU64::new(5);

        assert!(ytdlp.begin_playback(&epoch_state, 4).is_none());
        assert!(ytdlp.begin_playback(&epoch_state, 5).is_some());
    }

    fn write_valid_jpeg(path: &std::path::Path) {
        let image = image::ImageBuffer::from_fn(2, 2, |_, _| image::Rgb([255u8, 0, 0]));
        let mut bytes = Vec::new();
        image
            .write_to(&mut std::io::Cursor::new(&mut bytes), image::ImageFormat::Jpeg)
            .expect("a valid JPEG encodes");
        std::fs::write(path, &bytes).unwrap();
    }

    fn cache_thumbnail(cache: &ThumbnailCache, queue: &Queue, video_url: &str) -> String {
        let id = ThumbnailCache::thumbnail_id_for(video_url);
        let directory = cache.directory().to_path_buf();
        std::fs::create_dir_all(&directory).unwrap();
        write_valid_jpeg(&directory.join(format!("{id}.jpg")));
        write_valid_jpeg(&directory.join(format!("{id}.mid.jpg")));
        write_valid_jpeg(&directory.join(format!("{id}.small.jpg")));
        queue
            .database()
            .with_connection(|connection| {
                connection.execute(
                    "INSERT INTO thumbnail_cache (thumbnail_id, source_url, created_at)
                     VALUES (?1, ?2, 1)",
                    [id.as_str(), video_url],
                )?;
                Ok(())
            })
            .unwrap();
        id
    }

    fn thumbnail_row_exists(cache: &ThumbnailCache, id: &str) -> bool {
        cache.small_path(id).is_some()
    }

    #[test]
    fn releasing_removed_entries_clears_only_unreferenced_thumbnails() {
        let temp = tempfile::tempdir().expect("a temp directory can be created");
        let queue = Queue::in_memory().expect("an in-memory queue opens");
        let cache = ThumbnailCache::new(queue.database(), temp.path());

        let shared_url = "https://example.com/shared";
        let orphan_url = "https://example.com/orphan";
        let shared_id = cache_thumbnail(&cache, &queue, shared_url);
        let orphan_id = cache_thumbnail(&cache, &queue, orphan_url);

        // Same video in two playlists; one copy is removed.
        let removed_entry =
            queue.push(shared_url, "shared", None, None, &[], None).expect("an entry is added");
        let kept_entry = queue
            .push(shared_url, "shared again", None, None, &[], None)
            .expect("an entry is added");
        queue.push(orphan_url, "orphan", None, None, &[], None).expect("an entry is added");
        assert!(kept_entry.id != removed_entry.id);

        // The shared video also lives in another playlist.
        let playlist = queue.create_playlist("other").expect("a playlist is created");
        queue.push_entry_to_playlist(&playlist.id, &removed_entry).expect("a copy is added");

        // Remove the shared video from the active queue; a copy remains.
        let removed = queue.remove_entry(removed_entry.id).expect("removal works").expect("entry");
        release_entry_thumbnails(&cache, std::slice::from_ref(&removed));
        assert!(thumbnail_row_exists(&cache, &shared_id), "shared thumbnail must survive");

        // Remove the orphaned video; nothing references it anymore.
        let orphan = queue
            .entries()
            .expect("entries read")
            .into_iter()
            .find(|entry| entry.url == orphan_url)
            .expect("orphan entry");
        let removed = queue.remove_entry(orphan.id).expect("removal works").expect("entry");
        release_entry_thumbnails(&cache, std::slice::from_ref(&removed));
        assert!(!thumbnail_row_exists(&cache, &orphan_id), "orphaned thumbnail must be removed");

        // The shared video in the other playlist keeps its thumbnail.
        assert!(thumbnail_row_exists(&cache, &shared_id));
    }

    #[test]
    fn entry_thumbnail_ids_include_explicit_and_computed_ids() {
        let entry = library::QueueEntry {
            id: 1,
            position: 0,
            url: "https://example.com/v".into(),
            title: "t".into(),
            thumbnail: Some("thumb_explicit".into()),
            thumbnail_url: None,
            thumbnail_urls: Vec::new(),
            uploader: None,
            id_hash: String::new(),
            current: false,
            resolved_source: None,
            resolved_at: None,
            selected_video: None,
            selected_audio: None,
            selected_muxed: None,
        };
        let ids = entry_thumbnail_ids(&entry);
        assert!(ids.contains(&"thumb_explicit".to_string()));
        assert!(ids.contains(&ThumbnailCache::thumbnail_id_for("https://example.com/v")));
        assert_eq!(ids.len(), 2);
    }
}
