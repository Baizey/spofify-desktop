//! Media projections for the exact authenticated origin. Only validated bundle
//! extras with explicit offline transfer permission may enter the saved store.
//!
//! API integration helpers (implemented in `api.rs`):
//! ```ignore
//! impl Api {
//!     // Validate API/session ownership and liveness; return canonical origin and
//!     // the immutable authenticated account ID (not mutable presentation fields).
//!     pub(crate) fn authenticated_account<'a, 's>(&'a self, session: &'s Session)
//!         -> Result<(&'a str, &'s str), ApiError>;
//!     // Authenticated GET of one encoded track ID and a fixed resource suffix.
//!     // Same-origin only; no redirects, retries, proxies, query, or absolute URL.
//!     // Require 200 and exactly one Content-Type, normalized to MIME essence;
//!     // enforce the allowed MIME list and max_bytes (including chunked bodies),
//!     // check the session before/after I/O, and preserve 401 revocation/status.
//!     pub(crate) async fn track_resource(
//!         &self, session: &Session, track_id: &str, resource: crate::media::TrackResource,
//!     ) -> Result<(String, Vec<u8>), ApiError>;
//! }
//! ```

use std::{io::Cursor, time::Duration};

use image::{ImageDecoder, ImageFormat, ImageReader, Limits};
use serde::{Deserialize, Serialize};

#[path = "media/saved.rs"]
pub(crate) mod saved;
use url::Url;

use crate::api::{Api, ApiError, Session};

const INVALID: ApiError = ApiError {
    message: "This track’s media details are unavailable.",
    expired: false,
    status: 0,
};
const ALGORITHM: &str = "energy-u8-v1";
const MAX_PIXELS: u32 = 4 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TrackResource {
    Lyrics,
    Waveform,
    Artwork,
}

impl TrackResource {
    pub(crate) fn suffix(self) -> &'static str {
        match self {
            Self::Lyrics => "lyrics",
            Self::Waveform => "waveform",
            Self::Artwork => "artwork",
        }
    }

    pub(crate) fn accept(self) -> &'static str {
        match self {
            Self::Lyrics | Self::Waveform => "application/json",
            Self::Artwork => "image/png, image/jpeg",
        }
    }

    pub(crate) fn accepts(self, mime: &str) -> bool {
        match self {
            Self::Lyrics | Self::Waveform => mime == "application/json",
            Self::Artwork => matches!(mime, "image/png" | "image/jpeg"),
        }
    }

    pub(crate) fn max_bytes(self) -> usize {
        match self {
            Self::Lyrics => 260 * 1024,
            Self::Waveform => 16 * 1024,
            Self::Artwork => 2 * 1024 * 1024,
        }
    }
}

/// Caller must apply the current session, track and request-occurrence fence
/// before accepting a response. No fetch loop, disk cache or external requests.
pub async fn lyrics(api: &Api, session: &Session, track_id: &str) -> Result<Lyrics, ApiError> {
    let (_, body) = api
        .track_resource(session, track_id, TrackResource::Lyrics)
        .await?;
    let result = parse_lyrics(&body, track_id)?;
    api.authenticated_account(session)?;
    Ok(result)
}

pub async fn waveform(api: &Api, session: &Session, track_id: &str) -> Result<Waveform, ApiError> {
    let (_, body) = api
        .track_resource(session, track_id, TrackResource::Waveform)
        .await?;
    let result = parse_waveform(&body, track_id)?;
    api.authenticated_account(session)?;
    Ok(result)
}

/// A 404 is an ordinary no-cover result. Use the application's static fallback.
pub async fn artwork(
    api: &Api,
    session: &Session,
    track_id: &str,
) -> Result<Option<Artwork>, ApiError> {
    let network = session.network_changes();
    let (mime, body) = match api
        .track_resource(session, track_id, TrackResource::Artwork)
        .await
    {
        Ok(value) => value,
        Err(err) if err.status == 404 => {
            api.authenticated_account(session)?;
            return Ok(None);
        }
        Err(err) => return Err(err),
    };
    let result = tokio::task::spawn_blocking(move || decode_artwork(&mime, &body))
        .await
        .map_err(|_| INVALID)??;
    api.authenticated_account(session)?;
    if network.has_changed().unwrap_or(true) || session.is_offline() {
        return Err(INVALID);
    }
    Ok(Some(result))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LyricsState {
    Pending,
    Plain,
    Timed,
    Instrumental,
    NotFound,
    Unavailable,
    Error,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LyricsReason {
    SourceNotConfigured,
    LocalInvalid,
    SourceFailed,
    NoMatch,
    SourceDeferred,
    SourceInvalid,
    RecordingUnavailable,
    AwaitingPlayback,
    AwaitingProcessing,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LyricsProvenance {
    LocalLrc,
    Embedded,
    Provider,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AttributionOwnership {
    Library,
    Provider,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct Attribution {
    pub name: String,
    pub ownership: AttributionOwnership,
    /// Display data only, never a fetch target.
    pub url: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LyricLine {
    pub start_ms: u64,
    pub text: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Lyrics {
    pub track_id: String,
    pub recording_version: String,
    pub source_generation: String,
    pub state: LyricsState,
    pub plain_text: Option<String>,
    pub lines: Vec<LyricLine>,
    pub reason: Option<LyricsReason>,
    pub provenance: Option<LyricsProvenance>,
    pub attribution: Option<Attribution>,
}

/// Last authored line at or before the observed playback position. The caller
/// supplies the validated, ordered starts; an empty timeline (e.g. plain text)
/// never gains an active line. Reject the entire timeline if it exceeds the
/// playback duration, even if the current line would otherwise be in bounds.
pub(crate) fn active_lyric_line(
    line_count: usize,
    start_ms: impl Fn(usize) -> Option<u64>,
    position: f32,
    duration: f32,
) -> Option<usize> {
    if !duration.is_finite()
        || duration <= 0.0
        || !position.is_finite()
        || position < 0.0
        || position > duration
        || start_ms(line_count.checked_sub(1)?)? > displayed_millis(duration)
    {
        return None;
    }
    let position = displayed_millis(position);
    let (mut lo, mut hi) = (0, line_count);
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        if start_ms(mid)? <= position {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    lo.checked_sub(1)
}

// Restore an exact authored millisecond boundary (e.g. 0.900 s) if it
// round-trips to the displayed clock value. Don't round arbitrary fractions
// up or cast line starts to f32: distinct authored times can then collapse.
fn displayed_millis(seconds: f32) -> u64 {
    let millis = f64::from(seconds) * 1000.0;
    let nearest = millis.round();
    if (nearest / 1000.0) as f32 == seconds {
        nearest as u64
    } else {
        millis as u64
    }
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct LyricsWire {
    version: u8,
    track_id: String,
    recording_version: String,
    source_generation: String,
    state: LyricsState,
    plain_text: Option<String>,
    lines: Vec<LyricLine>,
    reason: Option<LyricsReason>,
    provenance: Option<LyricsProvenance>,
    attribution: Option<Attribution>,
    offline_transfer_allowed: bool,
}

fn parse_lyrics(body: &[u8], id: &str) -> Result<Lyrics, ApiError> {
    parse_lyrics_wire(body, id).map(Lyrics::from)
}

fn parse_lyrics_wire(body: &[u8], id: &str) -> Result<LyricsWire, ApiError> {
    if body.len() > TrackResource::Lyrics.max_bytes() {
        return Err(INVALID);
    }
    let mut wire: LyricsWire = serde_json::from_slice(body).map_err(|_| INVALID)?;
    if wire.version != 1
        || wire.track_id != id
        || !identity(&wire.recording_version)
        || !valid_lyric_generation(&wire.source_generation)
        || wire.offline_transfer_allowed
            != matches!(wire.state, LyricsState::Plain | LyricsState::Timed)
        || wire.lines.len() > 2048
    {
        return Err(INVALID);
    }
    let text = wire.plain_text.as_deref().unwrap_or_default();
    if !lyric_text(text, 64 * 1024) {
        return Err(INVALID);
    }
    match wire.state {
        LyricsState::Plain
            if !text.trim().is_empty()
                && wire.lines.is_empty()
                && text.split('\n').count() <= 2048
                && text.split('\n').all(|line| line.len() <= 4096) =>
        {
            ()
        }
        // Go includes a plain transcription alongside timed LRC/embedded rows.
        // Validate both; the timed reader renders only the authored rows.
        LyricsState::Timed
            if wire.lines.iter().map(|line| line.text.len()).sum::<usize>() <= 64 * 1024
                && wire
                    .lines
                    .windows(2)
                    .all(|lines| lines[0].start_ms <= lines[1].start_ms)
                && wire
                    .lines
                    .iter()
                    .all(|line| line.start_ms <= 86_400_000 && lyric_text(&line.text, 4096))
                && wire.lines.iter().any(|line| !line.text.trim().is_empty()) =>
        {
            ()
        }
        LyricsState::Pending
        | LyricsState::Instrumental
        | LyricsState::NotFound
        | LyricsState::Unavailable
        | LyricsState::Error
            if text.is_empty() && wire.lines.is_empty() =>
        {
            ()
        }
        _ => return Err(INVALID),
    }
    if let Some(attribution) = &mut wire.attribution {
        if attribution.name.trim().is_empty() || !lyric_text(&attribution.name, 256) {
            return Err(INVALID);
        }
        if attribution
            .url
            .as_deref()
            .is_some_and(|url| !safe_attribution_url(url))
        {
            attribution.url = None;
        }
    } else if matches!(
        wire.state,
        LyricsState::Plain | LyricsState::Timed | LyricsState::Instrumental
    ) {
        return Err(INVALID);
    }
    Ok(wire)
}

impl From<LyricsWire> for Lyrics {
    fn from(wire: LyricsWire) -> Self {
        Self {
            track_id: wire.track_id,
            recording_version: wire.recording_version,
            source_generation: wire.source_generation,
            state: wire.state,
            plain_text: wire.plain_text.filter(|text| !text.is_empty()),
            lines: wire.lines,
            reason: wire.reason,
            provenance: wire.provenance,
            attribution: wire.attribution,
        }
    }
}

// This is opaque response metadata, not a schema version or a source allowlist.
fn valid_lyric_generation(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 512
        && value == value.trim()
        && !value.chars().any(char::is_control)
}

fn lyric_text(text: &str, max: usize) -> bool {
    text.len() <= max
        && !text
            .chars()
            .any(|c| c.is_control() && !matches!(c, '\n' | '\t'))
}

fn safe_attribution_url(raw: &str) -> bool {
    raw.len() <= 2048
        && raw.starts_with("https://")
        && !raw.contains(['?', '#', '\\'])
        && raw.bytes().all(|byte| (0x21..=0x7e).contains(&byte))
        && !raw[8..].split('/').next().unwrap_or("").contains('@')
        && Url::parse(raw).is_ok_and(|url| {
            url.has_host() && url.username().is_empty() && url.password().is_none()
        })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WaveformState {
    Ready,
    Unavailable,
    Queued,
    Running,
    Stale,
    Unsupported,
    Missing,
    Error,
    Timeout,
    Cancelled,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Waveform {
    pub track_id: String,
    pub state: WaveformState,
    pub source_generation: String,
    pub product_version: Option<String>,
    pub envelope: Option<Envelope>,
    pub integrated_loudness_lufs: Option<f64>,
}

/// Display evidence, not request progress. Only a settled response or a
/// verified absence can replace the user's waveform with the plain rail.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) enum DisplayWaveform {
    #[default]
    Unknown,
    Unavailable,
    Ready(Envelope),
}

impl From<Waveform> for DisplayWaveform {
    fn from(wave: Waveform) -> Self {
        use WaveformState::*;
        match wave.state {
            Ready => wave.envelope.map_or(Self::Unknown, Self::Ready),
            Queued | Running => Self::Unknown,
            Unavailable | Stale | Unsupported | Missing | Error | Timeout | Cancelled => {
                Self::Unavailable
            }
        }
    }
}

impl DisplayWaveform {
    pub(crate) fn for_decoder(self, duration: Option<Duration>) -> Self {
        let Self::Ready(envelope) = self else {
            return self;
        };
        match duration {
            Some(d) if !d.is_zero() && !envelope.bins.is_empty() => {
                if envelope.matches_duration(d) {
                    Self::Ready(envelope)
                } else {
                    Self::Unavailable
                }
            }
            _ => Self::Unknown,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Envelope {
    pub frames: u64,
    pub sample_rate: u32,
    pub channels: u8,
    pub duration: Duration,
    /// Display-ready, track-relative energy levels; 0 represents silence.
    pub bins: Vec<u8>,
}

impl Envelope {
    pub(crate) fn matches_duration(&self, duration: Duration) -> bool {
        !duration.is_zero()
            && !self.bins.is_empty()
            && self.duration.abs_diff(duration) <= self.duration_tolerance()
    }

    /// The visual envelope may differ from playback by up to one bin, with
    /// a small allowance for rounded duration metadata.
    pub(crate) fn duration_tolerance(&self) -> Duration {
        Duration::from_millis(250).max(self.duration / self.bins.len().max(1) as u32)
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct WaveformWire {
    version: u8,
    track_id: String,
    state: WaveformState,
    source_generation: String,
    algorithm_version: String,
    #[serde(default, deserialize_with = "present")]
    product_version: Option<String>,
    #[serde(default, deserialize_with = "present")]
    frames: Option<u64>,
    #[serde(default, deserialize_with = "present")]
    sample_rate: Option<u32>,
    #[serde(default, deserialize_with = "present")]
    channels: Option<u8>,
    #[serde(default, deserialize_with = "present")]
    duration_seconds: Option<f64>,
    #[serde(default, deserialize_with = "present")]
    bins: Option<Vec<u8>>,
    #[serde(default, deserialize_with = "present")]
    integrated_loudness_lufs: Option<f64>,
}

// A v1 optional field is omitted, never explicitly null.
fn present<'de, D: serde::Deserializer<'de>, T: Deserialize<'de>>(
    d: D,
) -> Result<Option<T>, D::Error> {
    T::deserialize(d).map(Some)
}

fn parse_waveform(body: &[u8], id: &str) -> Result<Waveform, ApiError> {
    if body.len() > TrackResource::Waveform.max_bytes() {
        return Err(INVALID);
    }
    let wire: WaveformWire = serde_json::from_slice(body).map_err(|_| INVALID)?;
    if wire.version != 1
        || wire.track_id != id
        || wire.algorithm_version != ALGORITHM
        || (!wire.source_generation.is_empty() && !identity(&wire.source_generation))
        || wire
            .product_version
            .as_deref()
            .is_some_and(|value| !identity(value))
    {
        return Err(INVALID);
    }
    if wire.integrated_loudness_lufs.is_some_and(|value| {
        wire.state != WaveformState::Ready || !value.is_finite() || value < -70.0
    }) {
        return Err(INVALID);
    }
    let envelope = match (
        wire.state,
        wire.frames,
        wire.sample_rate,
        wire.channels,
        wire.duration_seconds,
        wire.bins,
    ) {
        (
            WaveformState::Ready,
            Some(frames),
            Some(sample_rate @ 1..=192_000),
            Some(channels @ 1..=2),
            Some(seconds),
            Some(bins),
        ) => {
            if wire.source_generation.is_empty()
                || wire.product_version.is_none()
                || frames == 0
                || frames > u64::from(sample_rate) * 7200
                || bins.len() as u64 != frames.min(2048)
            {
                return Err(INVALID);
            }
            let duration = frames as f64 / f64::from(sample_rate);
            if !seconds.is_finite() || seconds <= 0.0 || (duration - seconds).abs() > 1e-8 {
                return Err(INVALID);
            }
            Some(Envelope {
                frames,
                sample_rate,
                channels,
                duration: Duration::from_secs_f64(duration),
                bins,
            })
        }
        (state, None, None, None, None, None) if state != WaveformState::Ready => None,
        _ => return Err(INVALID),
    };
    Ok(Waveform {
        track_id: wire.track_id,
        state: wire.state,
        source_generation: wire.source_generation,
        product_version: wire.product_version,
        envelope,
        integrated_loudness_lufs: wire.integrated_loudness_lufs,
    })
}

fn identity(s: &str) -> bool {
    !s.is_empty() && s.len() <= 256 && !s.chars().any(|c| c.is_control() || c.is_whitespace())
}

pub struct Artwork {
    pub width: u32,
    pub height: u32,
    /// Row-major, tightly packed, straight-alpha RGBA8; no encoded metadata/URLs.
    pub rgba: Vec<u8>,
}

fn artwork_format(mime: &str) -> Option<ImageFormat> {
    match mime {
        "image/png" => Some(ImageFormat::Png),
        "image/jpeg" => Some(ImageFormat::Jpeg),
        "image/webp" => Some(ImageFormat::WebP),
        _ => None,
    }
}

fn decode_artwork(mime: &str, body: &[u8]) -> Result<Artwork, ApiError> {
    if body.is_empty() || body.len() > TrackResource::Artwork.max_bytes() {
        return Err(INVALID);
    }
    let format = artwork_format(mime).ok_or(INVALID)?;
    if image::guess_format(body).ok() != Some(format) {
        return Err(INVALID);
    }
    let mut reader = ImageReader::with_format(Cursor::new(body), format);
    let mut limits = Limits::default();
    limits.max_image_width = Some(4096);
    limits.max_image_height = Some(4096);
    limits.max_alloc = Some(64 * 1024 * 1024);
    reader.limits(limits);
    let decoder = reader.into_decoder().map_err(|_| INVALID)?;
    let (width, height) = decoder.dimensions();
    if width == 0 || height == 0 || width > 4096 || height > 4096 || width * height > MAX_PIXELS {
        return Err(INVALID);
    }
    let rgba = image::DynamicImage::from_decoder(decoder)
        .map_err(|_| INVALID)?
        .into_rgba8()
        .into_raw();
    Ok(Artwork {
        width,
        height,
        rgba,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{
        ExtendedColorType, ImageEncoder,
        codecs::{jpeg::JpegEncoder, png::PngEncoder},
    };
    use serde_json::{Value, json};

    fn timed() -> Value {
        json!({"version":1,"trackId":"track","recordingVersion":"recording","sourceGeneration":"local-v1",
            "state":"timed","plainText":"first\nsecond", "lines":[{"startMs":250,"text":"first"},{"startMs":250,"text":"second"},
            {"startMs":900,"text":""}],"offlineTransferAllowed":true,"provenance":"local_lrc",
            "attribution":{"name":"Fixture","ownership":"library","url":"https://credit.invalid/"}})
    }

    #[test]
    fn timed_lyrics_use_actual_playback_and_keep_equal_timestamps() {
        let data = timed();
        let body = serde_json::to_vec(&data).unwrap();
        let model = parse_lyrics(&body, "track").unwrap();
        assert_eq!(model.plain_text.as_deref(), Some("first\nsecond"));
        let active = |position, duration| {
            active_lyric_line(
                model.lines.len(),
                |i| Some(model.lines[i].start_ms),
                position,
                duration,
            )
        };
        assert_eq!(active(0.249, 1.0), None);
        assert_eq!(active(0.250, 1.0), Some(1));
        assert_eq!(active(0.900, 1.0), Some(2));
        assert_eq!(active(1.0, 1.0), Some(2));
        assert_eq!(active(1.001, 1.0), None);
        assert_eq!(active(0.250, f32::NAN), None);
        assert_eq!(active(0.0, 0.0), None);
        assert_eq!(active(0.250, 0.899), None);
        assert_eq!(active(0.89999, 1.0), Some(1));
        assert_eq!(active(0.900, 0.900), Some(2));
        assert_eq!(active(f32::INFINITY, 1.0), None);
        assert_eq!(active(-0.1, 1.0), None);
        assert!(parse_lyrics(&body, "other").is_err());
        let mut invalid = data;
        invalid["lines"][2]["startMs"] = 249.into();
        assert!(parse_lyrics(&serde_json::to_vec(&invalid).unwrap(), "track").is_err());
        invalid["lines"][2]["startMs"] = 86_400_001.into();
        assert!(parse_lyrics(&serde_json::to_vec(&invalid).unwrap(), "track").is_err());
    }

    #[test]
    fn lyrics_accept_opaque_generation_without_relaxing_v1_validation() {
        let mut data = timed();
        data["sourceGeneration"] = "lrclib-signature-v2".into();
        let parse = |data: &Value| parse_lyrics(&serde_json::to_vec(data).unwrap(), "track");
        assert_eq!(
            parse(&data).unwrap().source_generation,
            "lrclib-signature-v2"
        );
        for (key, value) in [
            ("sourceGeneration", json!("")),
            ("sourceGeneration", json!("source\nnext")),
            ("sourceGeneration", json!("x".repeat(513))),
            ("version", json!(2)),
            ("trackId", json!("different")),
            ("offlineTransferAllowed", json!(false)),
            ("plainText", json!("x".repeat(64 * 1024 + 1))),
            ("plainText", json!("control\u{0000}")),
            ("lines", json!([])),
            ("state", json!("not_found")),
            ("provenance", json!("unknown")),
            ("attribution", Value::Null),
        ] {
            let mut bad = data.clone();
            bad[key] = value;
            assert!(parse(&bad).is_err(), "accepted invalid {key}");
        }
    }

    #[test]
    fn distinct_timed_lyric_boundaries_do_not_collapse_in_long_playback() {
        let starts = [36_000_000, 36_000_001];
        let active = |duration| {
            active_lyric_line(starts.len(), |i| starts.get(i).copied(), 36_000.0, duration)
        };
        assert_eq!(active(36_001.0), Some(0));
        assert_eq!(active(36_000.0), None);
    }

    #[test]
    fn plain_lyrics_do_not_invent_timing_and_reject_mixed_payloads() {
        fn parse(data: &Value) -> Result<Lyrics, ApiError> {
            parse_lyrics(&serde_json::to_vec(data).unwrap(), "track")
        }
        let mut data = timed();
        data["state"] = "plain".into();
        data["plainText"] = "Literal lyrics\nsecond line".into();
        assert!(parse(&data).is_err());
        data["lines"] = json!([]);
        data["attribution"]["url"] = "https://credit.invalid/?".into();
        let model = parse(&data).unwrap();
        assert!(model.lines.is_empty());
        assert_eq!(
            active_lyric_line(model.lines.len(), |_| unreachable!(), 0.0, 1.0),
            None
        );
        assert_eq!(model.attribution.unwrap().url, None);
        data["offlineTransferAllowed"] = false.into();
        assert!(parse(&data).is_err());
    }

    #[test]
    fn lyrics_without_text_require_transfer_denial() {
        let mut data = timed();
        data.as_object_mut().unwrap().remove("plainText");
        data["lines"] = json!([]);
        for state in [
            "pending",
            "instrumental",
            "not_found",
            "unavailable",
            "error",
        ] {
            data["state"] = state.into();
            data["offlineTransferAllowed"] = false.into();
            let body = serde_json::to_vec(&data).unwrap();
            assert!(parse_lyrics(&body, "track").is_ok(), "rejected {state}");
            data["offlineTransferAllowed"] = true.into();
            let body = serde_json::to_vec(&data).unwrap();
            assert!(parse_lyrics(&body, "track").is_err(), "allowed {state}");
        }
    }

    #[test]
    fn waveform_distinguishes_real_silence_from_missing_and_validates_shape() {
        fn parse(data: &Value) -> Result<Waveform, ApiError> {
            parse_waveform(&serde_json::to_vec(data).unwrap(), "track")
        }
        let mut data = json!({"version":1,"trackId":"track","state":"ready","sourceGeneration":"source",
            "algorithmVersion":ALGORITHM,"productVersion":"product","frames":3,"sampleRate":48_000,
            "channels":2,"durationSeconds":0.0000625,"bins":[0,0,0]});
        let model = parse(&data).unwrap().envelope.unwrap();
        assert_eq!(model.bins, [0, 0, 0]);
        assert_eq!(model.duration_tolerance(), Duration::from_millis(250));
        data["bins"] = json!([0, 256, 0]);
        assert!(parse(&data).is_err());
        data["bins"] = json!([0, 0]);
        assert!(parse(&data).is_err());
        data["bins"] = json!([0, 0, 0]);
        data["durationSeconds"] = 1.into();
        assert!(parse(&data).is_err());
        data["state"] = "missing".into();
        assert!(parse(&data).is_err());
        let missing = json!({"version":1,"trackId":"track","state":"missing","sourceGeneration":"","algorithmVersion":ALGORITHM});
        assert!(parse(&missing).unwrap().envelope.is_none());
    }

    #[test]
    fn waveform_requires_energy_version_in_every_state() {
        let parse = |data: &Value| parse_waveform(&serde_json::to_vec(data).unwrap(), "track");
        for state in [
            "ready",
            "unavailable",
            "queued",
            "running",
            "stale",
            "unsupported",
            "missing",
            "error",
            "timeout",
            "cancelled",
        ] {
            let mut data = if state == "ready" {
                saved::tests::content("track")["waveform"].take()
            } else {
                json!({"version":1,"trackId":"track","state":state,"sourceGeneration":"source",
                    "algorithmVersion":"energy-u8-v1"})
            };
            assert!(parse(&data).is_ok(), "rejected {state}");
            data["algorithmVersion"] = json!("peak-u8-two-pass-v1-half-up");
            assert!(parse(&data).is_err(), "accepted legacy {state}");
        }
    }

    #[test]
    fn waveform_loudness_is_optional_finite_and_ready_only() {
        let prefix = format!(
            r#"{{"version":1,"trackId":"track","state":"ready","sourceGeneration":"source","algorithmVersion":"{ALGORITHM}","productVersion":"product","frames":3,"sampleRate":48000,"channels":2,"durationSeconds":0.0000625,"bins":[10,20,30]"#
        );
        let parse =
            |fields: &str| parse_waveform(format!("{prefix}{fields}}}").as_bytes(), "track");
        let unmeasured = parse("").unwrap();
        assert_eq!(unmeasured.integrated_loudness_lufs, None);
        for (raw, expected) in [("-12.4", -12.4), ("0", 0.0), ("-70", -70.0)] {
            let measured = parse(&format!(r#", "integratedLoudnessLufs":{raw}"#)).unwrap();
            assert_eq!(measured.integrated_loudness_lufs, Some(expected));
            assert_eq!(measured.envelope, unmeasured.envelope);
        }
        for invalid in [
            "null",
            r#""-12.4""#,
            "true",
            "[0]",
            "1e999",
            "NaN",
            "-70.1",
            r#"0,"integratedLoudnessLufs":-12.4"#,
        ] {
            assert!(
                parse(&format!(r#", "integratedLoudnessLufs":{invalid}"#)).is_err(),
                "{invalid}"
            );
        }
        assert!(parse(r#", "integratedLoudnessLUFS":-12.4"#).is_err());
        assert!(parse_waveform(format!(r#"{{"version":1,"trackId":"track","state":"missing","sourceGeneration":"","algorithmVersion":"{ALGORITHM}","integratedLoudnessLufs":-12.4}}"#).as_bytes(), "track").is_err());
    }

    #[test]
    #[ignore = "requires the current Go waveform GET for the varying tone"]
    fn exact_go_waveform_wire_pair() {
        let dir = std::path::PathBuf::from(std::env::var_os("SPOFIFY_WAVEFORM_WIRE_DIR").unwrap());
        let body = std::fs::read(dir.join("tone.json")).unwrap();
        let tone = parse_waveform(&body, "tone").unwrap();
        assert_eq!(tone.integrated_loudness_lufs, Some(-24.7));
        let envelope = tone.envelope.unwrap();
        assert_eq!(envelope.duration, Duration::from_secs(1));
        assert_eq!(envelope.bins.len(), 2048);
        let levels = crate::presentation::seekbar::timeline_levels(&envelope.bins);
        assert_eq!(levels.len(), 128);
        assert_eq!(levels[0], 6.0 / 255.0);
        assert_eq!(levels[31], 228.0 / 255.0);
        assert_eq!(levels[127], 5.0 / 255.0);
    }

    #[test]
    fn artwork_decodes_png_jpeg_and_rejects_wrong_format_or_limits() {
        let mut png = Vec::new();
        PngEncoder::new(&mut png)
            .write_image(&[8, 16, 32, 128], 1, 1, ExtendedColorType::Rgba8)
            .unwrap();
        let image = decode_artwork("image/png", &png).unwrap();
        assert_eq!((image.width, image.height), (1, 1));
        assert_eq!(image.rgba, [8, 16, 32, 128]);
        assert!(decode_artwork("image/jpeg", &png).is_err());
        assert!(decode_artwork("image/png", &png[..28]).is_err());
        let mut jpeg = Vec::new();
        JpegEncoder::new(&mut jpeg)
            .encode(&[80, 80, 80], 1, 1, ExtendedColorType::Rgb8)
            .unwrap();
        let image = decode_artwork("image/jpeg", &jpeg).unwrap();
        assert_eq!((image.width, image.height, image.rgba[3]), (1, 1, 255));
        assert!(
            decode_artwork(
                "image/png",
                &vec![0; TrackResource::Artwork.max_bytes() + 1]
            )
            .is_err()
        );
    }
}
