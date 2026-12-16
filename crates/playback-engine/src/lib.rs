//! The libmpv playback engine.
//!
//! # Layer 1 of the isolation ladder
//!
//! This crate owns one capability: *driving an mpv player*. It knows
//! nothing about URLs, streams, toolkits or the user interface. Its whole
//! surface is [`Engine`], a thin, thread safe wrapper around a libmpv
//! handle, plus [`VideoRenderer`] for drawing frames.
//!
//! The crate deliberately does not expose `rsmpv` types: everything the
//! outside world needs is spelled out here, so the rest of Flatline never
//! has to learn the mpv client API.

pub mod render;

use std::fmt;
use std::path::Path;

pub use render::{GlProcAddress, VideoRenderer};

/// The loudest volume the player accepts, in percent.
///
/// mpv's default ceiling is 130; Flatline raises it to 100 so the slider
/// reaches unity gain at 100%.
pub const MAX_VOLUME: f64 = 100.0;

/// How far ahead mpv is allowed to buffer, in seconds.
///
/// The limit is effectively removed so that a paused media keeps downloading
/// to its end instead of stopping at the usual readahead window.
const CACHE_SECONDS: &str = "1000000000";

/// How much packet metadata the demuxer may keep.
///
/// With `cache-on-disk` this counts metadata, not the cached payload, so a
/// large value is what lets the whole media stay buffered and the already
/// downloaded ranges stay seekable.
const DEMUXER_MAX_BYTES: &str = "1024MiB";

/// How the player evens out perceived loudness between media.
///
/// Different videos are mastered at different loudness, so the same volume
/// slider position can be whisper-quiet on one and deafening on the next.
/// Only a filter that measures the audio itself can fix that on streams:
/// ReplayGain needs loudness tags the streams do not carry, and a measured
/// two-pass `loudnorm` needs the whole file before playback can start.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VolumeNormalization {
    /// No loudness processing; the audio plays untouched.
    Off,
    /// Realtime dynamic normalization (ffmpeg `dynaudnorm`).
    ///
    /// The gain is ridden smoothly towards a constant RMS level, which is
    /// a loudness proxy, so quiet and loud videos settle at the same
    /// perceived volume without clipping or flattening the dynamics
    /// inside a video. `r=0.5` is the target RMS, `f=250`/`g=31` smooth
    /// the gain over several seconds so scenes do not pump, `m=10` caps
    /// the boost at +20 dB, `p=0.95` keeps peaks below clipping, and
    /// `s=25` only prunes extreme peaks enough to let quiet media reach
    /// the target.
    Dynamic,
    /// Single-pass EBU R128 loudness targeting (ffmpeg `loudnorm`).
    ///
    /// Targets -16 LUFS with a -1.5 dB true-peak ceiling. Without the
    /// measured values of a first pass it reacts to short-term loudness,
    /// so it can pump on dynamic material; it is offered for media whose
    /// integrated loudness should sit at a broadcast reference.
    Loudnorm,
}

impl VolumeNormalization {
    /// The mpv `af` value implementing this mode, empty for `Off`.
    pub fn filter(self) -> &'static str {
        match self {
            Self::Off => "",
            Self::Dynamic => "lavfi=[dynaudnorm=f=250:g=31:p=0.95:m=10:r=0.5:s=25]",
            Self::Loudnorm => "lavfi=[loudnorm=I=-16:TP=-1.5:LRA=11]",
        }
    }
}

/// How long a live stream buffers before playback starts or resumes.
///
/// Kept within the UI's live-edge window so playback starts quickly while
/// still being presented as live.
const LIVE_PRE_BUFFER_SECONDS: u32 = 4;

/// A span of the media that mpv has already downloaded.
///
/// The ranges are in stream timestamps, in seconds, and are not necessarily
/// ordered or disjoint: the demuxer reports them as it fills them in.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BufferedRange {
    /// The first timestamp that is buffered.
    pub start: f64,
    /// The last timestamp that is buffered.
    pub end: f64,
}

/// Keeps a volume inside the range the player accepts.
fn clamp_volume(volume: f64) -> f64 {
    volume.clamp(0.0, MAX_VOLUME)
}

/// Keeps a playback speed inside the range the interface exposes.
fn clamp_speed(speed: f64) -> f64 {
    speed.clamp(0.0, 2.0)
}

/// Why playback of a file ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EndReason {
    /// The end of the media was reached.
    Eof,
    /// Playback was stopped from the outside.
    Stop,
    /// The player is shutting down.
    Quit,
    /// An error aborted playback.
    Error,
    /// A reason this crate does not know about.
    Other,
}

/// Something the player reported.
#[derive(Debug, Clone, PartialEq)]
pub enum EngineEvent {
    /// The player began loading a new file.
    StartFile,
    /// A file finished loading and decoding started.
    FileLoaded,
    /// Playback of a file ended.
    EndFile {
        /// Why it ended.
        reason: EndReason,
        /// The error message, when the reason is [`EndReason::Error`].
        error: Option<String>,
    },
    /// A log line from mpv.
    Log {
        /// Severity, e.g. `error` or `warn`.
        level: String,
        /// The message itself.
        text: String,
    },
    /// The player is going away.
    Shutdown,
}

/// The user agent used when the extractor does not provide one.
///
/// It mirrors a current desktop Chrome so a server that sniffs the agent does
/// not reject the request merely because it is mpv.
const DEFAULT_USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) \
     AppleWebKit/537.36 (KHTML, like Gecko) Chrome/145.0.0.0 Safari/537.36";

/// Converts a raw cookie string into a `Cookie` header value.
///
/// Attributes such as `Domain` and `Path` are not header values and would be
/// sent to the server as cookies if kept, so only `name=value` pairs survive.
fn cookies_to_header(raw: &str) -> Option<String> {
    let pairs: Vec<String> = raw
        .split(';')
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .filter_map(|part| {
            let lower = part.to_ascii_lowercase();
            if lower.starts_with("domain=")
                || lower.starts_with("path=")
                || lower.starts_with("expires=")
                || lower.starts_with("max-age=")
                || lower.starts_with("samesite=")
                || lower == "secure"
                || lower == "httponly"
                || lower.starts_with("priority=")
            {
                return None;
            }
            part.contains('=').then(|| part.to_string())
        })
        .collect();
    (!pairs.is_empty()).then(|| pairs.join("; "))
}

/// What should be played.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadRequest {
    /// The primary media URL. For a split stream this is the video only URL.
    pub media: String,
    /// The URL of an audio stream that has to be attached separately.
    pub audio: Option<String>,
}

impl LoadRequest {
    /// A request for a single, self contained media URL.
    pub fn new(media: impl Into<String>) -> Self {
        Self { media: media.into(), audio: None }
    }

    /// A request that attaches an extra audio stream.
    pub fn with_audio(media: impl Into<String>, audio: impl Into<String>) -> Self {
        Self { media: media.into(), audio: Some(audio.into()) }
    }
}

/// Everything that can go wrong while talking to mpv.
#[derive(Debug)]
pub enum Error {
    /// mpv rejected a command or a property.
    Mpv(rsmpv::Error),
    /// The on-disk stream cache directory could not be created.
    Cache(std::io::Error),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Mpv(error) => write!(f, "mpv error: {error}"),
            Error::Cache(error) => write!(f, "the stream buffer could not be prepared: {error}"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Mpv(error) => Some(error),
            Error::Cache(error) => Some(error),
        }
    }
}

impl From<rsmpv::Error> for Error {
    fn from(value: rsmpv::Error) -> Self {
        Error::Mpv(value)
    }
}

/// Adds a log line to every mpv operation that can fail.
trait LogMpv<T> {
    /// Logs the failure and converts it into the engine's error type.
    fn logged(self, operation: &str) -> Result<T, Error>;
}

impl<T> LogMpv<T> for Result<T, rsmpv::Error> {
    fn logged(self, operation: &str) -> Result<T, Error> {
        self.map_err(|error| {
            app_logging::error(format!("libmpv could not {operation}: {error}"));
            Error::Mpv(error)
        })
    }
}

/// A running mpv player.
///
/// The handle is shared, so the engine can be used from the thread that
/// drives the user interface and from background threads at the same time.
#[derive(Clone)]
pub struct Engine {
    core: std::sync::Arc<rsmpv::Mpv>,
}

impl Engine {
    /// Creates a player configured for embedding.
    ///
    /// The player renders into an OpenGL context that the embedder provides,
    /// so `vo` is fixed to `libmpv` and no window is ever created.
    ///
    /// Downloaded media is kept in an append-only cache file below
    /// `cache_dir`, so a paused or scrubbed media is buffered to disk instead
    /// of being thrown away. The directory is created when it is missing.
    ///
    /// `pre_buffer_seconds` controls how many seconds of content are buffered
    /// before playback starts. A value of 0 disables the initial wait.
    pub fn new(cache_dir: impl AsRef<Path>, pre_buffer_seconds: u32) -> Result<Engine, Error> {
        let cache_dir_path = cache_dir.as_ref();
        app_logging::debug(format!(
            "creating the libmpv engine: cache_dir={} pre_buffer_seconds={pre_buffer_seconds}",
            cache_dir_path.display()
        ));
        let result = (|| -> Result<Engine, Error> {
            std::fs::create_dir_all(cache_dir_path).map_err(|error| {
                app_logging::error(format!(
                    "the stream buffer directory could not be created: path={} error={error}",
                    cache_dir_path.display()
                ));
                Error::Cache(error)
            })?;
            let cache_dir = cache_dir_path.to_string_lossy();
            let pre_buffer = pre_buffer_seconds.to_string();

            let mpv = rsmpv::Mpv::builder()?
                .set_property("vo", "libmpv")?
                .set_property("config", "no")?
                .set_property("terminal", "no")?
                .set_property("idle", "yes")?
                .set_property("keep-open", "yes")?
                .set_property("hwdec", "auto-safe")?
                .set_property("audio-display", "no")?
                .set_property("osd-level", "0")?
                .set_property("input-default-bindings", "no")?
                .set_property("input-vo-keyboard", "no")?
                .set_property("title", "Flatline")?
                .set_property("volume-max", MAX_VOLUME)?
                // Keep reading the stream ahead even while playback is paused, and
                // write the packets to Flatline's own folder so the downloaded
                // parts survive a seek instead of being discarded.
                .set_property("cache", "yes")?
                .set_property("cache-on-disk", "yes")?
                .set_property("demuxer-cache-dir", cache_dir.as_ref())?
                .set_property("cache-secs", CACHE_SECONDS)?
                .set_property("demuxer-max-bytes", DEMUXER_MAX_BYTES)?
                .set_property("demuxer-max-back-bytes", DEMUXER_MAX_BYTES)?
                // Wait for at least pre_buffer_seconds of content before starting
                // playback. `cache-pause-initial` (default yes) pauses initially until
                // the readahead buffer is filled; `demuxer-readahead-secs` sets the
                // target fill level in seconds.
                .set_property("cache-pause-initial", "yes")?
                .set_property("demuxer-readahead-secs", pre_buffer.as_str())?
                .set_property("cache-pause-wait", pre_buffer.as_str())?
                .build()?;

            // mpv does not deliver file lifecycle events until they are requested.
            for event in [
                rsmpv::sys::MPV_EVENT_START_FILE,
                rsmpv::sys::MPV_EVENT_FILE_LOADED,
                rsmpv::sys::MPV_EVENT_END_FILE,
            ] {
                mpv.request_event(event, true)?;
            }

            Ok(Engine { core: std::sync::Arc::new(mpv) })
        })();
        match &result {
            Ok(_) => app_logging::notice(format!(
                "libmpv engine ready: cache_dir={} pre_buffer_seconds={pre_buffer_seconds}",
                cache_dir_path.display()
            )),
            Err(error) => app_logging::error(format!(
                "the libmpv engine could not be created: cache_dir={} error={error}",
                cache_dir_path.display()
            )),
        }
        result
    }

    /// Opens a media, replacing whatever was playing before.
    ///
    /// When the request carries a separate audio stream, it is attached with
    /// mpv's per file `audio-file` option, which is how a video only stream
    /// and an audio only stream are played together.
    pub fn load(&self, request: &LoadRequest) -> Result<(), Error> {
        // `loadfile` takes the per-file options as a map, which keeps an URL
        // that contains a comma from being split into two options. The `-1`
        // is the insertion index mpv requires before the options argument.
        let mut arguments = vec![
            rsmpv::Node::String("loadfile".into()),
            rsmpv::Node::String(request.media.clone()),
            rsmpv::Node::String("replace".into()),
        ];
        if let Some(audio) = &request.audio {
            arguments.push(rsmpv::Node::Int64(-1));
            arguments.push(rsmpv::Node::Map(vec![(
                "audio-file".to_string(),
                rsmpv::Node::String(audio.clone()),
            )]));
        }
        app_logging::debug(format!(
            "libmpv loadfile: media={} audio={:?}",
            request.media, request.audio
        ));
        self.core.command_node(&rsmpv::Node::Array(arguments)).logged("load a media")?;
        Ok(())
    }

    /// Stops playback and unloads the current media.
    pub fn stop(&self) -> Result<(), Error> {
        self.core.command(&["stop"]).logged("stop playback")?;
        Ok(())
    }

    /// Applies the request context extracted for a stream to mpv.
    ///
    /// yt-dlp signs URLs for a particular client, and the server rejects the
    /// request unless the same headers arrive. The list is replaced on every
    /// load so headers from the previous media cannot leak into the next one.
    pub fn apply_stream_request(
        &self,
        http_headers: Option<&std::collections::BTreeMap<String, String>>,
        cookies: Option<&str>,
    ) -> Result<(), Error> {
        let mut fields = Vec::new();
        let mut user_agent = None;
        let mut referer = None;
        let mut has_cookie = false;
        if let Some(headers) = http_headers {
            for (name, value) in headers {
                if name.eq_ignore_ascii_case("User-Agent") {
                    user_agent = Some(value.as_str());
                } else if name.eq_ignore_ascii_case("Referer")
                    || name.eq_ignore_ascii_case("Referrer")
                {
                    referer = Some(value.as_str());
                } else if name.eq_ignore_ascii_case("Cookie") {
                    has_cookie = true;
                    fields.push(format!("{name}: {value}"));
                } else {
                    fields.push(format!("{name}: {value}"));
                }
            }
        }
        if !has_cookie
            && let Some(raw) = cookies.filter(|c| !c.is_empty())
            && let Some(cookie) = cookies_to_header(raw)
        {
            fields.push(format!("Cookie: {cookie}"));
        }

        let list = rsmpv::Node::Array(fields.into_iter().map(rsmpv::Node::String).collect());
        self.core.set_property("http-header-fields", list).logged("set http-header-fields")?;
        self.core
            .set_property("user-agent", user_agent.unwrap_or(DEFAULT_USER_AGENT))
            .logged("set user-agent")?;
        self.core.set_property("referrer", referer.unwrap_or("")).logged("set referrer")?;
        Ok(())
    }

    /// Continues playback.
    pub fn play(&self) -> Result<(), Error> {
        self.core.set_property("pause", false).logged("resume playback")?;
        Ok(())
    }

    /// Pauses playback.
    pub fn pause(&self) -> Result<(), Error> {
        self.core.set_property("pause", true).logged("pause playback")?;
        Ok(())
    }

    /// Switches between playing and paused.
    pub fn toggle_pause(&self) -> Result<(), Error> {
        let paused = self.core.get_property::<bool>("pause").logged("read the pause state")?;
        self.core.set_property("pause", !paused).logged("toggle playback")?;
        Ok(())
    }

    /// Seeks to an absolute position in seconds.
    pub fn seek(&self, seconds: f64) -> Result<(), Error> {
        self.core
            .command(&["seek", &seconds.to_string(), "absolute"])
            .logged("seek to an absolute position")?;
        Ok(())
    }

    /// Seeks by an offset in seconds.
    ///
    /// A negative offset goes back in time. This is what a live stream needs
    /// when the user wants to replay a moment that just passed.
    pub fn seek_relative(&self, seconds: f64) -> Result<(), Error> {
        self.core
            .command(&["seek", &seconds.to_string(), "relative"])
            .logged("seek relative to the current position")?;
        Ok(())
    }

    /// Jumps to the live edge of a live stream.
    ///
    /// mpv has no dedicated command for it. A relative seek far past the end
    /// is clamped to the end of the seekable range, which is exactly the live
    /// edge of a stream that is still being produced.
    pub fn seek_to_live_edge(&self) -> Result<(), Error> {
        if let Some(edge) = self.seekable_end() {
            self.seek(edge)?;
        } else {
            self.core
                .command(&["seek", "1000000000", "relative"])
                .logged("seek to the live edge")?;
        }
        Ok(())
    }

    /// The latest timestamp mpv can seek to in its current demuxer cache.
    ///
    /// Live streams keep downloading while paused, so this is a better
    /// estimate of the live edge than the paused playback position.
    pub fn seekable_end(&self) -> Option<f64> {
        self.buffered_ranges().into_iter().map(|range| range.end).max_by(f64::total_cmp)
    }

    /// The spans of the media that are already downloaded into the cache.
    ///
    /// A media that is paused keeps filling this in until its end; a media
    /// that was scrubbed may report several disjoint ranges. The caller can
    /// show them without ever distinguishing a full download from a seek.
    pub fn buffered_ranges(&self) -> Vec<BufferedRange> {
        let Ok(state) = self.core.get_property("demuxer-cache-state") else {
            return Vec::new();
        };
        buffered_ranges_from_cache(&state)
    }

    /// Sets the volume, in mpv's cubic percent.
    ///
    /// The value is clamped to `0..=`[`MAX_VOLUME`], so a stray click on the
    /// slider can never ask mpv for something it refuses. Note that mpv maps
    /// this percent to a linear gain with `(volume / 100)^3`; callers that want
    /// a linear-gain slider have to undo that curve before calling.
    pub fn set_volume(&self, volume: f64) -> Result<(), Error> {
        self.core.set_property("volume", clamp_volume(volume)).logged("set the volume")?;
        Ok(())
    }

    /// Sets how perceived loudness is evened out between media.
    ///
    /// The filter chain is replaced wholesale, so turning normalization
    /// off restores the untouched audio. It is applied on every load by
    /// the caller, next to the pre-buffer settings.
    pub fn set_volume_normalization(&self, mode: VolumeNormalization) -> Result<(), Error> {
        self.core.set_property("af", mode.filter()).logged("set the volume normalization")?;
        Ok(())
    }

    /// Sets the playback speed, where `1.0` is the normal rate.
    ///
    /// The value is clamped to `0.0..=2.0`, the range the interface exposes.
    pub fn set_speed(&self, speed: f64) -> Result<(), Error> {
        self.core.set_property("speed", clamp_speed(speed)).logged("set the playback speed")?;
        Ok(())
    }

    /// The current playback speed, where `1.0` is the normal rate.
    pub fn speed(&self) -> f64 {
        self.core.get_property::<f64>("speed").unwrap_or(1.0)
    }

    /// Mutes or unmutes the player.
    pub fn set_muted(&self, muted: bool) -> Result<(), Error> {
        self.core.set_property("mute", muted).logged("change the mute state")?;
        Ok(())
    }

    /// Updates the pre-buffer settings for the next load.
    ///
    /// For live streams, playback buffers a short window so it can start or
    /// resume quickly while staying within the UI's live-edge window. For
    /// regular media, the configured `pre_buffer_seconds` is used.
    pub fn set_pre_buffer(&self, pre_buffer_seconds: u32, is_live: bool) -> Result<(), Error> {
        let seconds = if is_live { LIVE_PRE_BUFFER_SECONDS } else { pre_buffer_seconds };
        let pre_buffer = seconds.to_string();
        self.core.set_property("cache-pause-initial", "yes").logged(if is_live {
            "set the live initial pre-buffer"
        } else {
            "enable the initial pre-buffer"
        })?;
        self.core.set_property("demuxer-readahead-secs", pre_buffer.as_str()).logged(
            if is_live { "set the live readahead buffer" } else { "set the readahead buffer" },
        )?;
        self.core.set_property("cache-pause-wait", pre_buffer.as_str()).logged(if is_live {
            "set the live cache wait"
        } else {
            "set the initial cache wait"
        })?;
        Ok(())
    }

    /// The current playback position in seconds.
    pub fn position(&self) -> f64 {
        self.core.get_property::<f64>("time-pos").unwrap_or(0.0)
    }

    /// The current playback position when the player can report a readable value.
    pub fn position_opt(&self) -> Option<f64> {
        self.core.get_property::<f64>("time-pos").ok()
    }

    /// The duration of the current media in seconds.
    pub fn duration(&self) -> f64 {
        self.core.get_property::<f64>("duration").unwrap_or(0.0)
    }

    /// Whether playback is currently paused.
    pub fn is_paused(&self) -> bool {
        self.core.get_property::<bool>("pause").unwrap_or(false)
    }

    /// Whether the player is idle, i.e. no media is loaded.
    pub fn is_idle(&self) -> bool {
        self.core.get_property::<bool>("idle-active").unwrap_or(true)
    }

    /// Whether the player is decoding and drawing frames right now.
    ///
    /// The value stays false while a file is still being opened, while the
    /// player waits for data and while playback is paused.
    pub fn is_active(&self) -> bool {
        !self.core.get_property::<bool>("core-idle").unwrap_or(true)
    }

    /// Whether playback has to wait for data.
    ///
    /// mpv raises this flag when the network cannot feed the player fast
    /// enough, which is the moment the interface shows its loading dots.
    pub fn is_buffering(&self) -> bool {
        self.core.get_property::<bool>("paused-for-cache").unwrap_or(false)
    }

    /// The current volume.
    pub fn volume(&self) -> f64 {
        self.core.get_property::<f64>("volume").unwrap_or(100.0)
    }

    /// Whether the media has reached its end.
    pub fn is_eof(&self) -> bool {
        self.core.get_property::<bool>("eof-reached").unwrap_or(false)
    }

    /// Takes the next pending event, if there is one.
    pub fn poll_event(&self) -> Option<EngineEvent> {
        let event = self.core.poll_event()?;
        Some(match event {
            rsmpv::Event::StartFile { .. } => {
                app_logging::debug("libmpv started loading a file");
                EngineEvent::StartFile
            }
            rsmpv::Event::FileLoaded => {
                app_logging::debug("libmpv finished loading the file");
                EngineEvent::FileLoaded
            }
            rsmpv::Event::EndFile { reason, error, .. } => {
                let reason = match reason {
                    rsmpv::EndFileReason::Eof => EndReason::Eof,
                    rsmpv::EndFileReason::Stop => EndReason::Stop,
                    rsmpv::EndFileReason::Quit => EndReason::Quit,
                    rsmpv::EndFileReason::Error => EndReason::Error,
                    _ => EndReason::Other,
                };
                let error = error.map(|error| error.to_string());
                match (&reason, &error) {
                    (EndReason::Error, Some(error)) => {
                        app_logging::error(format!("libmpv ended playback with an error: {error}"))
                    }
                    (EndReason::Error, None) => {
                        app_logging::error("libmpv ended playback with an unspecified error")
                    }
                    _ => app_logging::debug(format!("libmpv ended playback: reason={reason:?}")),
                }
                EngineEvent::EndFile { reason, error }
            }
            rsmpv::Event::LogMessage(message) => {
                let level = message.level;
                let text = message.text.trim_end().to_string();
                // Only a real mpv error is worth a log line. The rest is
                // per-frame chatter that would drown the flow logs.
                if level == "fatal" || level == "error" {
                    app_logging::warning(format!("libmpv [{level}]: {text}"));
                }
                EngineEvent::Log { level, text }
            }
            rsmpv::Event::Shutdown => {
                app_logging::notice("libmpv shut down");
                EngineEvent::Shutdown
            }
            _ => return None,
        })
    }

    /// Registers a callback that fires whenever mpv has something to say.
    ///
    /// The callback runs on an mpv owned thread, so it must not block.
    pub fn set_wakeup_callback(&self, callback: impl Fn() + Send + Sync + 'static) {
        self.core.set_wakeup_callback(callback);
    }

    /// Creates the renderer that draws the video.
    ///
    /// # Safety
    ///
    /// The call has to happen while an OpenGL context is current, and that
    /// context has to stay current for every later use of the renderer.
    pub unsafe fn create_renderer(&self, gl: GlProcAddress) -> Result<VideoRenderer, Error> {
        // SAFETY: the caller guarantees that an OpenGL context is current,
        // which is the obligation of the constructor below.
        unsafe { VideoRenderer::create(self.core.clone(), gl) }.map_err(|error| {
            app_logging::error(format!("libmpv could not create the video renderer: {error}"));
            error
        })
    }
}

/// The spans mpv reports in its current demuxer cache state.
fn buffered_ranges_from_cache(state: &rsmpv::Node) -> Vec<BufferedRange> {
    let rsmpv::Node::Map(state) = state else {
        return Vec::new();
    };
    let Some(rsmpv::Node::Array(ranges)) =
        state.iter().find_map(|(key, value)| (key == "seekable-ranges").then_some(value))
    else {
        return Vec::new();
    };

    ranges
        .iter()
        .filter_map(|range| {
            let rsmpv::Node::Map(fields) = range else {
                return None;
            };
            let mut start = None;
            let mut end = None;
            for (key, value) in fields {
                let rsmpv::Node::Double(seconds) = value else {
                    continue;
                };
                if !seconds.is_finite() {
                    continue;
                }
                match key.as_str() {
                    "start" => start = Some(*seconds),
                    "end" => end = Some(*seconds),
                    _ => {}
                }
            }
            match (start, end) {
                (Some(start), Some(end)) if end > start => Some(BufferedRange { start, end }),
                _ => None,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A cache directory of its own, so the tests never share cache files.
    fn cache_dir() -> std::path::PathBuf {
        std::env::temp_dir().join("flatline-playback-engine-tests").join("stream_buffer")
    }

    fn cache_state(ranges: &[(f64, f64)]) -> rsmpv::Node {
        rsmpv::Node::Map(vec![(
            "seekable-ranges".to_string(),
            rsmpv::Node::Array(
                ranges
                    .iter()
                    .map(|&(start, end)| {
                        rsmpv::Node::Map(vec![
                            ("start".to_string(), rsmpv::Node::Double(start)),
                            ("end".to_string(), rsmpv::Node::Double(end)),
                        ])
                    })
                    .collect(),
            ),
        )])
    }

    #[test]
    fn the_latest_seekable_range_is_the_live_edge() {
        let cache = cache_state(&[(10.0, 20.0), (30.0, 40.0)]);
        assert_eq!(
            buffered_ranges_from_cache(&cache)
                .into_iter()
                .map(|range| range.end)
                .max_by(f64::total_cmp),
            Some(40.0)
        );
    }

    #[test]
    fn the_cache_reports_every_buffered_span() {
        let cache = cache_state(&[(0.0, 30.0), (60.0, 90.0)]);
        assert_eq!(
            buffered_ranges_from_cache(&cache),
            vec![BufferedRange { start: 0.0, end: 30.0 }, BufferedRange { start: 60.0, end: 90.0 },]
        );
    }

    #[test]
    fn empty_and_malformed_ranges_are_ignored() {
        let cache = rsmpv::Node::Map(vec![(
            "seekable-ranges".to_string(),
            rsmpv::Node::Array(vec![
                rsmpv::Node::Map(vec![
                    ("start".to_string(), rsmpv::Node::Double(20.0)),
                    ("end".to_string(), rsmpv::Node::Double(20.0)),
                ]),
                rsmpv::Node::Map(vec![
                    ("start".to_string(), rsmpv::Node::Double(1.0)),
                    ("end".to_string(), rsmpv::Node::String("broken".into())),
                ]),
            ]),
        )]);
        assert!(buffered_ranges_from_cache(&cache).is_empty());
    }

    #[test]
    fn unavailable_seekable_ranges_have_no_live_edge() {
        assert!(buffered_ranges_from_cache(&rsmpv::Node::None).is_empty());
    }

    #[test]
    fn a_new_engine_is_idle_and_has_no_duration() {
        // Creating an engine needs libmpv; skip the test when it is absent.
        let Ok(engine) = Engine::new(cache_dir(), 10) else {
            return;
        };
        assert!(engine.is_idle());
        assert_eq!(engine.duration(), 0.0);
    }

    #[test]
    fn a_new_engine_is_neither_active_nor_buffering() {
        let Ok(engine) = Engine::new(cache_dir(), 10) else {
            return;
        };
        assert!(!engine.is_active());
        assert!(!engine.is_buffering());
    }

    #[test]
    fn a_new_engine_has_no_seekable_live_edge() {
        let Ok(engine) = Engine::new(cache_dir(), 10) else {
            return;
        };
        assert_eq!(engine.seekable_end(), None);
        assert!(engine.buffered_ranges().is_empty());
    }

    #[test]
    fn load_requests_keep_their_parts() {
        let request =
            LoadRequest::with_audio("https://example.com/v.mp4", "https://example.com/a.m4a");
        assert_eq!(request.media, "https://example.com/v.mp4");
        assert_eq!(request.audio.as_deref(), Some("https://example.com/a.m4a"));
    }

    #[test]
    fn normalization_modes_map_to_their_audio_filter() {
        assert_eq!(VolumeNormalization::Off.filter(), "");
        assert_eq!(
            VolumeNormalization::Dynamic.filter(),
            "lavfi=[dynaudnorm=f=250:g=31:p=0.95:m=10:r=0.5:s=25]"
        );
        assert_eq!(VolumeNormalization::Loudnorm.filter(), "lavfi=[loudnorm=I=-16:TP=-1.5:LRA=11]");
    }

    #[test]
    fn a_new_engine_accepts_every_normalization_mode() {
        // Creating an engine needs libmpv; skip the test when it is absent.
        let Ok(engine) = Engine::new(cache_dir(), 10) else {
            return;
        };
        for mode in
            [VolumeNormalization::Dynamic, VolumeNormalization::Loudnorm, VolumeNormalization::Off]
        {
            assert!(engine.set_volume_normalization(mode).is_ok(), "{mode:?} rejected");
        }
    }

    #[test]
    fn volume_is_clamped_to_the_player_range() {
        assert_eq!(clamp_volume(-10.0), 0.0);
        assert_eq!(clamp_volume(50.0), 50.0);
        assert_eq!(clamp_volume(250.0), MAX_VOLUME);
    }

    #[test]
    fn speed_is_clamped_to_the_player_range() {
        assert_eq!(clamp_speed(-1.0), 0.0);
        assert_eq!(clamp_speed(1.0), 1.0);
        assert_eq!(clamp_speed(3.0), 2.0);
    }
}
