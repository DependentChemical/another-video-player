//! Settings loading and preference based stream selection.
//!
//! # Layer 1 of the isolation ladder
//!
//! This crate owns configuration parsing and turns a media catalog plus a URL
//! into a stream preference. It depends only on the shared media vocabulary.

pub mod form;

use std::path::Path;

use media_model::{AudioStream, MediaSource, Quality, VideoStream};
use regex::Regex;
use serde_json::Value;

const BUILTIN: &str = include_str!("../../../includes/settings.json");

/// The JavaScript runtime Flatline ships for `yt-dlp` to solve EJS challenges.
///
/// The runtime lives next to `yt-dlp` in the tool directory and is the one
/// every resolve uses.
pub const BUNDLED_JS_RUNTIME: &str = "deno";

/// The loaded settings document.
#[derive(Debug, Clone)]
pub struct Settings {
    document: Value,
}

/// The pre-buffer duration in seconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PreBufferSeconds(pub u32);

/// How strongly the player evens out perceived loudness between media.
///
/// `Dynamic` is the realtime normalizer meant for streamed media,
/// `Loudnorm` targets a fixed integrated loudness, and `Off` leaves the
/// audio untouched. The player crate owns the actual filters; this type
/// only records the user's choice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VolumeNormalization {
    /// No loudness processing.
    Off,
    /// Dynamically track loudness and ride the gain towards a constant level.
    Dynamic,
    /// Single-pass EBU R128 loudness targeting.
    Loudnorm,
}

impl VolumeNormalization {
    /// The setting value naming this mode.
    fn parse(value: &str) -> Self {
        match value.trim().to_ascii_lowercase().as_str() {
            "off" | "none" | "no" => Self::Off,
            "loudnorm" => Self::Loudnorm,
            _ => Self::Dynamic,
        }
    }
}

/// A configuration or selection error.
#[derive(Debug)]
pub enum Error {
    /// The JSON document could not be read or parsed.
    Invalid(String),
    /// No usable stream was found in the source catalog.
    NoStream,
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Invalid(message) => write!(f, "settings are invalid: {message}"),
            Self::NoStream => write!(f, "this source has no playable stream"),
        }
    }
}

impl std::error::Error for Error {}

impl Settings {
    /// Loads settings beside the executable, falling back to bundled defaults.
    pub fn load(path: impl AsRef<Path>) -> Result<Self, Error> {
        let path = path.as_ref();
        let content = match std::fs::read_to_string(path) {
            Ok(content) => content,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => BUILTIN.to_string(),
            Err(error) => return Err(Error::Invalid(error.to_string())),
        };
        Self::from_json(&content)
    }

    /// Parses settings from JSON text.
    pub fn from_json(json: &str) -> Result<Self, Error> {
        let json = json.strip_prefix('\u{feff}').unwrap_or(json);
        let document: Value =
            serde_json::from_str(json).map_err(|error| Error::Invalid(error.to_string()))?;
        if !document.get("Video-Settings").is_some_and(Value::is_object) {
            return Err(Error::Invalid("missing Video-Settings object".into()));
        }
        Ok(Self { document })
    }

    /// Returns the pre-buffer duration in seconds, or 3 as default.
    /// Reads from "value" field first, falls back to "default" if invalid.
    pub fn pre_buffer_seconds(&self) -> PreBufferSeconds {
        let seconds = self
            .document
            .pointer("/Player-Settings/Pre-Buffer/value")
            .and_then(|v| {
                // Try to read as u64 (handles positive integers)
                v.as_u64().or_else(|| {
                    // Try to read as i64 and check if positive
                    v.as_i64().and_then(|i| (i >= 0).then_some(i as u64))
                })
            })
            .or_else(|| {
                // Fallback to default
                self.document.pointer("/Player-Settings/Pre-Buffer/default").and_then(Value::as_u64)
            })
            .unwrap_or(3) as u32;
        PreBufferSeconds(seconds)
    }

    /// The configured volume normalization mode.
    ///
    /// An explicit `value` wins over `default`; anything unknown, blank or
    /// missing falls back to `Dynamic`, the realtime mode that works on
    /// streamed media without loudness tags.
    pub fn volume_normalization(&self) -> VolumeNormalization {
        let value = self
            .document
            .pointer("/Player-Settings/Volume-Normalization/value")
            .and_then(Value::as_str)
            .filter(|value| !value.trim().is_empty())
            .or_else(|| {
                self.document
                    .pointer("/Player-Settings/Volume-Normalization/default")
                    .and_then(Value::as_str)
            })
            .unwrap_or("Dynamic");
        VolumeNormalization::parse(value)
    }

    /// The configured log threshold, as written in `settings.json`.
    ///
    /// An explicit `value` wins over `default`; an absent or blank setting
    /// falls back to `NOTICE`. The value is returned as written so the logging
    /// crate can own the list of known level names.
    pub fn log_level(&self) -> String {
        self.document
            .pointer("/Logging/level/value")
            .and_then(Value::as_str)
            .or_else(|| self.document.pointer("/Logging/level/default").and_then(Value::as_str))
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or("NOTICE")
            .to_ascii_uppercase()
    }

    /// The JavaScript runtime yt-dlp uses to solve EJS challenges.
    ///
    /// Flatline ships exactly one runtime, so this is always the bundled
    /// one. The `js-runtime` entry of `settings.json` only records which
    /// runtime is meant; a value that names a runtime Flatline does not
    /// ship is ignored, because there would be no executable to point
    /// `yt-dlp` at.
    pub fn js_runtime(&self) -> String {
        BUNDLED_JS_RUNTIME.to_string()
    }

    /// Extra yt-dlp CLI arguments derived from settings.
    ///
    /// The global settings come first, followed by the free-form
    /// `YtDlp-Settings/Extra-Args/value` arguments that the user configured
    /// for every resolve.
    pub fn ytdlp_extra_args(&self, deno_path: Option<&std::path::Path>) -> Vec<String> {
        let mut args = Vec::new();
        if self.bool_setting("/YtDlp-Settings/force-ipv4", false) {
            args.push("-4".to_string());
        }
        let socket_timeout = self.u64_setting("/YtDlp-Settings/socket-timeout", 15).clamp(5, 120);
        if socket_timeout != 15 {
            args.push("--socket-timeout".to_string());
            args.push(socket_timeout.to_string());
        }
        let extractor_retries =
            self.u64_setting("/YtDlp-Settings/extractor-retries", 3).clamp(1, 10);
        if extractor_retries != 3 {
            args.push("--extractor-retries".to_string());
            args.push(extractor_retries.to_string());
        }
        // Point yt-dlp at the bundled runtime for EJS challenge solving. The
        // default runtimes are cleared first, so a runtime of the system
        // cannot take precedence over the managed one.
        if let Some(path) = deno_path {
            let abs = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
            args.push("--no-js-runtimes".to_string());
            args.push("--js-runtimes".to_string());
            args.push(format!("{BUNDLED_JS_RUNTIME}:{}", abs.display()));
        }
        args.extend(configured_arguments(self.document.pointer("/YtDlp-Settings/Extra-Args")));
        args
    }

    /// The per-site yt-dlp argument rules from `Video-Settings`.
    ///
    /// Every entry of `per-site/main-list` whose regex is valid and whose
    /// `yt-dlp-args/value` is not empty becomes a rule. Entries without the
    /// `yt-dlp-args` key simply contribute nothing, so a site may still
    /// carry only its source defaults.
    pub fn ytdlp_site_arg_rules(&self) -> Vec<(String, Vec<String>)> {
        let Some(items) =
            self.document.pointer("/Video-Settings/per-site/main-list").and_then(Value::as_object)
        else {
            return Vec::new();
        };
        let mut rules = Vec::new();
        for item in items.values() {
            let Some(pattern) = item
                .get("regex")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|pattern| !pattern.is_empty())
            else {
                continue;
            };
            let args = configured_arguments(item.get("yt-dlp-args"));
            if !args.is_empty() {
                rules.push((pattern.to_string(), args));
            }
        }
        rules
    }

    /// Configured yt-dlp socket timeout in seconds.
    pub fn ytdlp_socket_timeout_seconds(&self) -> u64 {
        self.u64_setting("/YtDlp-Settings/socket-timeout", 15).clamp(5, 120)
    }

    fn bool_setting(&self, base: &str, fallback: bool) -> bool {
        let value_path = format!("{base}/value");
        let default_path = format!("{base}/default");
        self.document
            .pointer(&value_path)
            .and_then(Value::as_bool)
            .or_else(|| self.document.pointer(&default_path).and_then(Value::as_bool))
            .unwrap_or(fallback)
    }

    fn u64_setting(&self, base: &str, fallback: u64) -> u64 {
        let value_path = format!("{base}/value");
        let default_path = format!("{base}/default");
        self.document
            .pointer(&value_path)
            .and_then(|v| {
                v.as_u64().or_else(|| v.as_i64().and_then(|i| (i >= 0).then_some(i as u64)))
            })
            .or_else(|| self.document.pointer(&default_path).and_then(Value::as_u64))
            .unwrap_or(fallback)
    }

    /// Whether a SponsorBlock category should be skipped during playback.
    ///
    /// A category is skipped when its explicit `value` is `true`, or when the
    /// value is unset/null and its `default` is `true`. Unknown categories
    /// default to `true` so the player stays safe when settings are extended.
    pub fn sponsorblock_skip(&self, category: &str) -> bool {
        let base = format!("/Player-Settings/SponsorBlock/{category}");
        let value_path = format!("{base}/value");
        let default_path = format!("{base}/default");
        self.document
            .pointer(&value_path)
            .and_then(Value::as_bool)
            .or_else(|| self.document.pointer(&default_path).and_then(Value::as_bool))
            .unwrap_or(true)
    }

    /// Chooses a playable stream using the matching site defaults or globals.
    pub fn select(&self, source: &MediaSource, url: &str) -> Result<Quality, Error> {
        let settings = self
            .document
            .get("Video-Settings")
            .ok_or_else(|| Error::Invalid("missing Video-Settings".into()))?;
        let global = settings
            .pointer("/global/sources-default")
            .ok_or_else(|| Error::Invalid("missing global sources-default".into()))?;
        if let Some(items) = settings.pointer("/per-site/main-list").and_then(Value::as_object) {
            for item in items.values() {
                let Some(pattern) = item.get("regex").and_then(Value::as_str) else { continue };
                let Ok(regex) = Regex::new(pattern) else { continue };
                if regex.is_match(url) {
                    let merged = merge_defaults(global, item.get("sources-default"));
                    if let Some(selection) = choose(source, &merged) {
                        return Ok(selection);
                    }
                }
            }
        }
        choose(source, global).ok_or(Error::NoStream)
    }
}

/// The arguments stored under an argument setting's `value` key.
///
/// The value is either a command-line string that is split on whitespace
/// while honouring quotes, or an array of ready-made arguments. A missing,
/// null or blank value means "no arguments".
fn configured_arguments(setting: Option<&Value>) -> Vec<String> {
    match setting.and_then(|setting| setting.get("value")) {
        Some(Value::String(text)) => split_arguments(text),
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(Value::as_str)
            .map(str::trim)
            .filter(|arg| !arg.is_empty())
            .map(str::to_string)
            .collect(),
        _ => Vec::new(),
    }
}

/// Splits a command-line string into arguments, honouring quotes.
///
/// Double-quoted text may contain backslash escapes; single-quoted text is
/// literal. This mirrors how a shell hands the argument list to a program,
/// so `--extractor-args "youtube:player_js_variant=tv"` becomes two
/// arguments instead of one.
fn split_arguments(input: &str) -> Vec<String> {
    let mut args = Vec::new();
    let mut current = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    let mut started = false;
    for ch in input.chars() {
        if escaped {
            current.push(ch);
            escaped = false;
            started = true;
            continue;
        }
        match ch {
            '\\' if in_double => escaped = true,
            '\'' if !in_double => {
                in_single = !in_single;
                started = true;
            }
            '"' if !in_single => {
                in_double = !in_double;
                started = true;
            }
            ch if ch.is_whitespace() && !in_single && !in_double => {
                if started || !current.is_empty() {
                    args.push(std::mem::take(&mut current));
                    started = false;
                }
            }
            ch => {
                current.push(ch);
                started = true;
            }
        }
    }
    if started || !current.is_empty() {
        args.push(current);
    }
    args.iter().map(|arg| arg.trim().to_string()).filter(|arg| !arg.is_empty()).collect()
}

fn preferences(value: &Value, key: &str) -> Vec<String> {
    value
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .map(str::to_ascii_lowercase)
        .collect()
}

fn merge_defaults(global: &Value, site: Option<&Value>) -> Value {
    let mut merged = serde_json::Map::new();
    for key in ["video", "audio", "combined"] {
        let site_value =
            site.and_then(|value| value.get(key)).and_then(Value::as_str).unwrap_or_default();
        let value = if site_value.split(',').any(|part| !part.trim().is_empty()) {
            site.and_then(|value| value.get(key)).cloned().unwrap_or(Value::Null)
        } else {
            global.get(key).cloned().unwrap_or(Value::Null)
        };
        merged.insert(key.to_string(), value);
    }
    Value::Object(merged)
}

fn choose(source: &MediaSource, defaults: &Value) -> Option<Quality> {
    let videos = preferences(defaults, "video");
    let audios = preferences(defaults, "audio");
    let combined = preferences(defaults, "combined");

    // The pair tier exhausts both ordered lists, including each size fallback.
    let split_video =
        video_choices(source.video_streams.iter().filter(|stream| !stream.has_audio), &videos);
    let split_audio = audio_choices(source.audio_streams.iter(), &audios);
    if let (Some(video), Some(audio)) = (split_video.first(), split_audio.first()) {
        return Some(Quality::Streams {
            video: Some(video.format_id.clone()),
            audio: Some(audio.format_id.clone()),
        });
    }

    // A combined stream is its own tier and never gets a second audio track.
    let combined_choices =
        video_choices(source.video_streams.iter().filter(|stream| stream.has_audio), &combined);
    if let Some(video) = combined_choices.first() {
        return Some(Quality::Streams { video: Some(video.format_id.clone()), audio: None });
    }

    // The video-only tier may pick a muxed stream, but never pairs audio itself.
    let video_choices = video_choices(source.video_streams.iter(), &videos);
    if let Some(video) = video_choices.first() {
        return Some(Quality::Streams { video: Some(video.format_id.clone()), audio: None });
    }

    let audio_choices = audio_choices(source.audio_streams.iter(), &audios);
    audio_choices
        .first()
        .map(|audio| Quality::Streams { video: None, audio: Some(audio.format_id.clone()) })
}

fn video_choices<'a>(
    streams: impl Iterator<Item = &'a VideoStream>,
    preferences: &[String],
) -> Vec<&'a VideoStream> {
    let streams: Vec<_> = streams.collect();
    if preferences.is_empty() || streams.is_empty() {
        return Vec::new();
    }

    let mut choices = Vec::new();
    for preference in preferences {
        if let Some(stream) = pick_video_exact(streams.iter().copied(), preference) {
            push_unique_video(&mut choices, stream);
        }
    }
    let fallback = if preferences.last().is_some_and(|pref| pref == "default") {
        streams.iter().copied().max_by_key(|stream| stream.rank())
    } else {
        pick_video_fallback(streams.iter().copied(), last_resolution(preferences))
    };
    if let Some(stream) = fallback {
        push_unique_video(&mut choices, stream);
    }
    // A symbolic-only list such as `default` still resolves when the source
    // has no default-marked format.
    if choices.is_empty()
        && let Some(stream) = streams.iter().copied().max_by_key(|stream| stream.rank())
    {
        choices.push(stream);
    }
    choices
}

fn push_unique_video<'a>(choices: &mut Vec<&'a VideoStream>, candidate: &'a VideoStream) {
    if !choices.iter().any(|stream| stream.format_id == candidate.format_id) {
        choices.push(candidate);
    }
}

fn audio_choices<'a>(
    streams: impl Iterator<Item = &'a AudioStream>,
    preferences: &[String],
) -> Vec<&'a AudioStream> {
    let streams: Vec<_> = streams.collect();
    if preferences.is_empty() || streams.is_empty() {
        return Vec::new();
    }

    let mut choices = Vec::new();
    for preference in preferences {
        if let Some(stream) = pick_audio_exact(streams.iter().copied(), preference) {
            push_unique_audio(&mut choices, stream);
        }
    }
    let fallback = if preferences.last().is_some_and(|pref| pref == "default") {
        streams.iter().copied().max_by_key(|stream| stream.rank())
    } else {
        pick_audio_fallback(streams.iter().copied(), last_bitrate(preferences))
    };
    if let Some(stream) = fallback {
        push_unique_audio(&mut choices, stream);
    }
    if choices.is_empty()
        && let Some(stream) = streams.iter().copied().max_by_key(|stream| stream.rank())
    {
        choices.push(stream);
    }
    choices
}

fn push_unique_audio<'a>(choices: &mut Vec<&'a AudioStream>, candidate: &'a AudioStream) {
    if !choices.iter().any(|stream| stream.format_id == candidate.format_id) {
        choices.push(candidate);
    }
}

fn pick_video_exact<'a>(
    streams: impl Iterator<Item = &'a VideoStream>,
    pref: &str,
) -> Option<&'a VideoStream> {
    let streams: Vec<_> = streams.collect();
    match pref {
        "best" => streams.into_iter().max_by_key(|stream| stream.rank()),
        "default" => streams.iter().copied().find(|stream| {
            stream.note.as_deref().is_some_and(|note| note.to_ascii_lowercase().contains("default"))
        }),
        _ => {
            let target = resolution(pref)?;
            let sized: Vec<_> = streams
                .into_iter()
                .filter_map(|stream| stream.height.map(|height| (height, stream)))
                .collect();
            sized
                .iter()
                .filter(|(height, _)| *height == target)
                .max_by_key(|(_, stream)| stream.rank())
                .map(|(_, stream)| *stream)
        }
    }
}

fn last_resolution(preferences: &[String]) -> Option<u32> {
    preferences.iter().filter_map(|pref| resolution(pref)).next_back()
}

fn pick_video_fallback<'a>(
    streams: impl Iterator<Item = &'a VideoStream>,
    target: Option<u32>,
) -> Option<&'a VideoStream> {
    let target = target?;
    let sized: Vec<_> =
        streams.filter_map(|stream| stream.height.map(|height| (height, stream))).collect();
    sized
        .iter()
        .filter(|(height, _)| *height < target)
        .max_by_key(|(height, stream)| (*height, stream.rank()))
        .or_else(|| {
            sized
                .iter()
                .filter(|(height, _)| *height > target)
                .min_by_key(|(height, stream)| (*height, std::cmp::Reverse(stream.rank())))
        })
        .map(|(_, stream)| *stream)
}

fn resolution(value: &str) -> Option<u32> {
    let lower = value.to_ascii_lowercase();
    match lower.as_str() {
        "2k" => Some(1440),
        "4k" => Some(2160),
        "8k" => Some(4320),
        _ => lower.strip_suffix('p').unwrap_or(&lower).parse().ok(),
    }
}

fn pick_audio_exact<'a>(
    streams: impl Iterator<Item = &'a AudioStream>,
    pref: &str,
) -> Option<&'a AudioStream> {
    let streams: Vec<_> = streams.collect();
    match pref {
        "best" => streams.into_iter().max_by_key(|stream| stream.rank()),
        "default" => streams.iter().copied().find(|stream| {
            stream.note.as_deref().is_some_and(|note| note.to_ascii_lowercase().contains("default"))
        }),
        _ => {
            let target: u64 = pref.strip_suffix("kbps").unwrap_or(pref).parse().ok()?;
            let sized: Vec<_> = streams
                .into_iter()
                .filter_map(|stream| stream.bitrate.map(|rate| (rate, stream)))
                .collect();
            sized
                .iter()
                .filter(|(rate, _)| *rate == target)
                .max_by_key(|(_, stream)| stream.rank())
                .map(|(_, stream)| *stream)
        }
    }
}

fn last_bitrate(preferences: &[String]) -> Option<u64> {
    preferences
        .iter()
        .filter_map(|pref| pref.strip_suffix("kbps").unwrap_or(pref).parse().ok())
        .next_back()
}

fn pick_audio_fallback<'a>(
    streams: impl Iterator<Item = &'a AudioStream>,
    target: Option<u64>,
) -> Option<&'a AudioStream> {
    let target = target?;
    let sized: Vec<_> =
        streams.filter_map(|stream| stream.bitrate.map(|rate| (rate, stream))).collect();
    sized
        .iter()
        .filter(|(rate, _)| *rate < target)
        .max_by_key(|(rate, stream)| (*rate, stream.rank()))
        .or_else(|| {
            sized
                .iter()
                .filter(|(rate, _)| *rate > target)
                .min_by_key(|(rate, stream)| (*rate, std::cmp::Reverse(stream.rank())))
        })
        .map(|(_, stream)| *stream)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn source() -> MediaSource {
        MediaSource {
            id: "id".into(),
            title: "title".into(),
            uploader: None,
            duration: None,
            thumbnail: None,
            thumbnails: Vec::new(),
            webpage_url: None,
            extractor: None,
            is_live: false,
            video_streams: [1080, 720, 600, 480, 360]
                .into_iter()
                .map(|height| VideoStream {
                    format_id: height.to_string(),
                    url: format!("https://media/{height}"),
                    ext: "mp4".into(),
                    width: Some(height * 16 / 9),
                    height: Some(height),
                    fps: Some(30.0),
                    video_codec: None,
                    total_bitrate: Some(height as u64),
                    file_size: None,
                    has_audio: false,
                    protocol: None,
                    language: None,
                    note: None,
                    http_headers: None,
                    cookies: None,
                })
                .chain(std::iter::once(VideoStream {
                    format_id: "muxed".into(),
                    url: "https://media/muxed".into(),
                    ext: "mp4".into(),
                    width: Some(1280),
                    height: Some(720),
                    fps: Some(30.0),
                    video_codec: None,
                    total_bitrate: Some(900),
                    file_size: None,
                    has_audio: true,
                    protocol: None,
                    language: None,
                    note: None,
                    http_headers: None,
                    cookies: None,
                }))
                .collect(),
            audio_streams: [64, 96, 128]
                .into_iter()
                .map(|bitrate| AudioStream {
                    format_id: bitrate.to_string(),
                    url: format!("https://media/audio/{bitrate}"),
                    ext: "m4a".into(),
                    audio_codec: None,
                    bitrate: Some(bitrate),
                    file_size: None,
                    language: None,
                    note: (bitrate == 64).then(|| "Default".into()),
                    protocol: None,
                    http_headers: None,
                    cookies: None,
                })
                .collect(),
        }
    }

    #[test]
    fn the_pre_buffer_defaults_to_three_seconds() {
        // Three seconds starts playback about as fast as a browser does,
        // while the cache keeps filling behind it; the bundled default and
        // an explicit null value both land there.
        let bundled = Settings::from_json(r#"{"Video-Settings":{}}"#).expect("settings parse");
        assert_eq!(bundled.pre_buffer_seconds(), PreBufferSeconds(3));

        let configured = Settings::from_json(
            r#"{"Video-Settings":{},"Player-Settings":{"Pre-Buffer":{"default":10,"value":7}}}"#,
        )
        .expect("settings parse");
        assert_eq!(configured.pre_buffer_seconds(), PreBufferSeconds(7));
    }

    #[test]
    fn sponsorblock_defaults_to_skip_when_unset() {
        let settings = Settings::from_json(r#"{"Video-Settings":{"global":{"sources-default":{"video":"best","audio":"best","combined":"best"}}}}"#).expect("settings parse");
        assert!(settings.sponsorblock_skip("sponsor"));
        assert!(settings.sponsorblock_skip("intro"));
        assert!(settings.sponsorblock_skip("unknown"));
    }

    #[test]
    fn sponsorblock_value_overrides_default() {
        let settings = Settings::from_json(r#"{"Video-Settings":{},"Player-Settings":{"SponsorBlock":{"sponsor":{"default":true,"value":false},"intro":{"default":false,"value":true},"outro":{"default":false,"value":null}}}}"#).expect("settings parse");
        assert!(!settings.sponsorblock_skip("sponsor"));
        assert!(settings.sponsorblock_skip("intro"));
        assert!(!settings.sponsorblock_skip("outro"));
    }

    #[test]
    fn site_defaults_override_global_defaults_and_resolution_aliases_work() {
        let settings = Settings::from_json(r#"{"Video-Settings":{"global":{"sources-default":{"video":"best","audio":"best","combined":"best"}},"per-site":{"main-list":{"Site":{"regex":"example\\.com","sources-default":{"video":"2k","audio":"default,best","combined":"best"}}}}}}"#).expect("settings parse");
        let selected = settings.select(&source(), "https://example.com/watch").expect("selects");
        assert_eq!(
            selected,
            Quality::Streams { video: Some("1080".into()), audio: Some("64".into()) }
        );
    }

    #[test]
    fn unavailable_split_quality_falls_back_to_combined() {
        let settings = Settings::from_json(r#"{"Video-Settings":{"global":{"sources-default":{"video":"","audio":"","combined":"720"}}}}"#).expect("settings parse");
        let selected = settings.select(&source(), "https://other.test").expect("selects");
        assert_eq!(selected, Quality::Streams { video: Some("muxed".into()), audio: None });
    }

    #[test]
    fn combined_is_tried_before_the_unpaired_video_tier() {
        let mut source = source();
        source.audio_streams.clear();
        let settings = serde_json::json!({"video":"best", "audio":"best", "combined":"720"});
        assert_eq!(
            choose(&source, &settings),
            Some(Quality::Streams { video: Some("muxed".into()), audio: None })
        );
    }

    #[test]
    fn video_tier_never_attaches_audio_when_pairing_was_not_selected() {
        let source = source();
        let settings = serde_json::json!({"video":"best", "audio":"", "combined":""});
        assert_eq!(
            choose(&source, &settings),
            Some(Quality::Streams { video: Some("1080".into()), audio: None })
        );
    }

    #[test]
    fn audio_only_sources_follow_the_configured_audio_preferences() {
        let mut source = source();
        source.video_streams.clear();
        let settings =
            serde_json::json!({"video":"best", "audio":"default,best", "combined":"best"});
        assert_eq!(
            choose(&source, &settings),
            Some(Quality::Streams { video: None, audio: Some("64".into()) })
        );
    }

    #[test]
    fn resolution_prefers_exact_then_lower_then_higher() {
        let source = source();
        assert_eq!(
            pick_video_exact(source.video_streams.iter().filter(|s| !s.has_audio), "480")
                .unwrap()
                .format_id,
            "480"
        );
        assert_eq!(
            pick_video_fallback(source.video_streams.iter().filter(|s| !s.has_audio), Some(500))
                .unwrap()
                .format_id,
            "480"
        );
        assert_eq!(
            pick_video_fallback(source.video_streams.iter().filter(|s| !s.has_audio), Some(200))
                .unwrap()
                .format_id,
            "360"
        );
    }

    #[test]
    fn later_exact_video_and_audio_choices_beat_earlier_numeric_fallbacks() {
        let source = source();
        let settings = serde_json::json!({"video":"900,480", "audio":"160,96", "combined":""});
        assert_eq!(
            choose(&source, &settings),
            Some(Quality::Streams { video: Some("480".into()), audio: Some("96".into()) })
        );
    }

    #[test]
    fn numeric_fallback_uses_the_last_requested_size_and_bitrate() {
        let source = source();
        let settings = serde_json::json!({"video":"900,500", "audio":"160,100", "combined":""});
        assert_eq!(
            choose(&source, &settings),
            Some(Quality::Streams { video: Some("480".into()), audio: Some("96".into()) })
        );
    }

    #[test]
    fn a_failed_final_default_uses_best_as_the_fallback_for_video_and_audio() {
        let mut source = source();
        for stream in &mut source.audio_streams {
            stream.note = None;
        }
        let settings =
            serde_json::json!({"video":"650,default", "audio":"100,default", "combined":""});
        assert_eq!(
            choose(&source, &settings),
            Some(Quality::Streams { video: Some("1080".into()), audio: Some("128".into()) })
        );
    }

    #[test]
    fn partial_and_empty_site_values_inherit_the_global_preferences() {
        let settings = Settings::from_json(r#"{"Video-Settings":{"global":{"sources-default":{"video":"best","audio":"default,best","combined":"best"}},"per-site":{"main-list":{"Site":{"regex":"example\\.com","sources-default":{"video":"720","audio":"","combined":""}}}}}}"#).expect("settings parse");
        assert_eq!(
            settings.select(&source(), "https://example.com/watch").expect("selects"),
            Quality::Streams { video: Some("720".into()), audio: Some("64".into()) }
        );
    }

    #[test]
    fn empty_preferences_do_not_select_streams_outside_the_settings_policy() {
        let source = source();
        let settings = serde_json::json!({"video":"", "audio":"", "combined":""});
        assert_eq!(choose(&source, &settings), None);
    }

    #[test]
    fn an_empty_catalog_returns_no_stream() {
        let mut source = source();
        source.video_streams.clear();
        source.audio_streams.clear();
        let settings = Settings::from_json(r#"{"Video-Settings":{"global":{"sources-default":{"video":"best","audio":"best","combined":"best"}}}}"#).expect("settings parse");
        assert!(matches!(settings.select(&source, "https://example.test"), Err(Error::NoStream)));
    }

    #[test]
    fn settings_accept_a_utf8_bom() {
        let json = "\u{feff}{\"Video-Settings\":{\"global\":{\"sources-default\":{\"video\":\"\",\"audio\":\"\",\"combined\":\"\"}},\"per-site\":{\"main-list\":{}}}}";
        assert!(Settings::from_json(json).is_ok());
    }

    #[test]
    fn the_log_level_uses_the_value_then_the_default_then_notice() {
        let explicit = Settings::from_json(
            r#"{"Video-Settings":{},"Logging":{"level":{"default":"WARNING","value":"debug"}}}"#,
        )
        .expect("settings parse");
        assert_eq!(explicit.log_level(), "DEBUG");

        let inherited = Settings::from_json(
            r#"{"Video-Settings":{},"Logging":{"level":{"default":"ERROR","value":null}}}"#,
        )
        .expect("settings parse");
        assert_eq!(inherited.log_level(), "ERROR");

        let missing = Settings::from_json(r#"{"Video-Settings":{}}"#).expect("settings parse");
        assert_eq!(missing.log_level(), "NOTICE");
    }

    #[test]
    fn ytdlp_settings_emit_extra_args() {
        let settings = Settings::from_json(
            r#"{"Video-Settings":{},"YtDlp-Settings":{"force-ipv4":{"value":true,"default":false},"socket-timeout":{"value":20,"default":15},"extractor-retries":{"value":5,"default":3}}}"#,
        )
        .expect("settings parse");
        assert_eq!(
            settings.ytdlp_extra_args(None),
            vec!["-4", "--socket-timeout", "20", "--extractor-retries", "5"]
        );
        assert_eq!(settings.ytdlp_socket_timeout_seconds(), 20);
    }

    #[test]
    fn global_extra_args_are_appended_to_the_derived_arguments() {
        let settings = Settings::from_json(
            r#"{"Video-Settings":{},"YtDlp-Settings":{"force-ipv4":{"value":true,"default":false},"Extra-Args":{"value":"--extractor-args \"youtube:player_js_variant=tv\"","default":null}}}"#,
        )
        .expect("settings parse");
        assert_eq!(
            settings.ytdlp_extra_args(None),
            vec!["-4", "--extractor-args", "youtube:player_js_variant=tv"]
        );
    }

    #[test]
    fn global_extra_args_accept_an_array_and_treat_null_as_empty() {
        let array = Settings::from_json(
            r#"{"Video-Settings":{},"YtDlp-Settings":{"Extra-Args":{"value":["--no-warnings","--flat-playlist"]}}}"#,
        )
        .expect("settings parse");
        assert_eq!(array.ytdlp_extra_args(None), vec!["--no-warnings", "--flat-playlist"]);

        let unset = Settings::from_json(
            r#"{"Video-Settings":{},"YtDlp-Settings":{"Extra-Args":{"value":null,"default":null}}}"#,
        )
        .expect("settings parse");
        assert!(unset.ytdlp_extra_args(None).is_empty());
    }

    #[test]
    fn site_rules_only_include_entries_with_an_argument_value() {
        let settings = Settings::from_json(
            r#"{"Video-Settings":{"per-site":{"main-list":{
                "Youtube":{"regex":"youtube\\.com","yt-dlp-args":{"extra":"--extractor-args \"youtube:player_js_variant=tv\""}},
                "Twitch":{"regex":"twitch\\.tv","yt-dlp-args":{"value":"--no-warnings"}},
                "Plain":{"regex":"example\\.com"}
            }}}}"#,
        )
        .expect("settings parse");

        let rules = settings.ytdlp_site_arg_rules();
        assert_eq!(rules.len(), 1);
        assert_eq!(rules[0].0, "twitch\\.tv");
        assert_eq!(rules[0].1, vec!["--no-warnings"]);
    }

    #[test]
    fn site_rules_split_quoted_arguments() {
        let settings = Settings::from_json(
            r#"{"Video-Settings":{"per-site":{"main-list":{"Youtube":{"regex":"youtube\\.com","yt-dlp-args":{"value":"--extractor-args \"youtube:player_js_variant=tv\" --no-warnings"}}}}}}"#,
        )
        .expect("settings parse");

        let rules = settings.ytdlp_site_arg_rules();
        assert_eq!(rules.len(), 1);
        assert_eq!(
            rules[0].1,
            vec!["--extractor-args", "youtube:player_js_variant=tv", "--no-warnings"]
        );
    }

    #[test]
    fn volume_normalization_uses_value_then_default_then_dynamic() {
        let settings = Settings::from_json(
            r#"{"Video-Settings":{},"Player-Settings":{"Volume-Normalization":{"default":"Off","value":"loudnorm"}}}"#,
        )
        .expect("settings parse");
        assert_eq!(settings.volume_normalization(), VolumeNormalization::Loudnorm);

        let settings = Settings::from_json(
            r#"{"Video-Settings":{},"Player-Settings":{"Volume-Normalization":{"default":"Off","value":null}}}"#,
        )
        .expect("settings parse");
        assert_eq!(settings.volume_normalization(), VolumeNormalization::Off);

        let settings = Settings::from_json(r#"{"Video-Settings":{},"Player-Settings":{}}"#)
            .expect("settings parse");
        assert_eq!(settings.volume_normalization(), VolumeNormalization::Dynamic);
    }

    #[test]
    fn deno_runtime_clears_default_js_runtimes() {
        let settings = Settings::from_json(
            r#"{"Video-Settings":{},"YtDlp-Settings":{"js-runtime":{"value":"deno","default":"deno"}}}"#,
        )
        .expect("settings parse");
        let args = settings.ytdlp_extra_args(Some(std::path::Path::new("tools/deno.exe")));
        assert_eq!(args[0], "--no-js-runtimes");
        assert_eq!(args[1], "--js-runtimes");
        assert!(args[2].starts_with("deno:"));
        assert!(args[2].contains("deno.exe"));
    }

    #[test]
    fn a_runtime_that_is_not_bundled_falls_back_to_the_bundled_one() {
        let settings = Settings::from_json(
            r#"{"Video-Settings":{},"YtDlp-Settings":{"js-runtime":{"value":"node","default":"node"}}}"#,
        )
        .expect("settings parse");

        assert_eq!(settings.js_runtime(), "deno");
    }

    #[test]
    fn the_bundled_runtime_is_deno() {
        let settings = Settings::from_json(r#"{"Video-Settings":{},"YtDlp-Settings":{}}"#)
            .expect("settings parse");
        assert_eq!(settings.js_runtime(), "deno");
    }
}
