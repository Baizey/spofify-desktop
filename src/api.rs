//! Authenticated native transport: bounded metadata and streamed audio.
//! No arbitrary request URLs, cookie jar, persistence, redirects or proxies.
//! Only authenticated reads can retry server backpressure. Mutations never replay here.

use std::{
    collections::HashSet,
    fmt,
    future::Future,
    net::IpAddr,
    sync::{Arc, Mutex, MutexGuard},
    time::{Duration, Instant},
};

use cookie::{Cookie, Expiration, time::OffsetDateTime};
use reqwest::{
    Client, RequestBuilder, Response,
    header::{self, HeaderValue},
};
use serde::Deserialize;
use tokio::sync::watch;
use url::Url;

#[path = "api_auth.rs"]
mod api_auth;
pub use api_auth::RememberedCredential;
pub(crate) use api_auth::RememberedLogin;
#[path = "catalog.rs"]
pub mod catalog;
#[path = "library.rs"]
pub mod library;
#[path = "preferences.rs"]
pub(crate) mod preferences;
#[path = "reconnect.rs"]
mod reconnect;
#[path = "api_tokens.rs"]
pub(crate) mod tokens;

pub const PAGE_SIZE: u32 = 20;
const LOGIN_BODY: usize = 8 * 1024;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
const BODY_STALL: Duration = Duration::from_secs(5);
// Both v1 track endpoints hash on Go before sending headers, with a 30s
// server budget. That prep is not a stalled client body or a track deadline.
const OFFLINE_PREP_TIMEOUT: Duration = Duration::from_secs(35);
const SOCKET_TIMEOUT: Duration = Duration::from_secs(4);
const TICKET_BODY: usize = 1024;
const OFFLINE_MEDIA_BODY: usize = 16 * 1024;
const OFFLINE_COLLECTION_BODY: usize = 2 * 1024 * 1024;
const OFFLINE_AUDIO_TYPES: [&str; 8] = [
    "audio/mpeg",
    "audio/flac",
    "audio/mp4",
    "audio/aac",
    "audio/ogg",
    "audio/wav",
    "audio/aiff",
    "audio/webm",
];

/// All messages are local constants. Never retains a transport error, URL or server body.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ApiError {
    pub message: &'static str,
    pub expired: bool,
    /// HTTP status, or zero for local validation/transport failures.
    pub status: u16,
}

impl fmt::Display for ApiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.message)
    }
}

impl std::error::Error for ApiError {}

impl ApiError {
    pub(crate) fn is_retryable_lyric_transport_failure(self) -> bool {
        self == LYRIC_TRANSPORT_INTERRUPTED
    }

    pub(crate) fn can_retry_account_upgrade(self) -> bool {
        self.can_retry_restore() || self == STALE_DENIAL
    }

    pub(crate) fn can_retry_offline_read(self) -> bool {
        // 429 already exhausted the authenticated GET budget. Only the pin
        // scheduler may reconcile later, respecting the server's wait floor.
        !self.expired && self.can_retry_restore()
    }

    pub(crate) fn can_retry_rule_read(self) -> bool {
        // Catalog searches map transport failures to NETWORK. Personal pages
        // classify transient errors before redacting the transport details.
        !self.expired && (self == NETWORK || self.can_retry_restore())
    }

    pub(crate) fn cancels_media(self) -> bool {
        self.expired || self == OFFLINE || self == STALE_DENIAL
    }

    pub(crate) fn identifies_unavailable_audio(self) -> bool {
        matches!(self.status, 404 | 410)
    }
}

const INVALID_ORIGIN: ApiError =
    error("Enter an HTTP or HTTPS server address without a path, credentials, query, or fragment.");
const INVALID_RESPONSE: ApiError = error("The server returned an incompatible API response.");
const INVALID_INPUT: ApiError = error("The request contains invalid or oversized input.");
const NETWORK: ApiError =
    error("Unable to reach the server. Check your connection and server address.");
const LYRIC_TRANSPORT_INTERRUPTED: ApiError = error("The lyrics connection was interrupted.");
const OFFLINE: ApiError = error("This session is offline.");
const EXPIRED: ApiError = ApiError {
    message: "Your session has expired. Sign in again.",
    expired: true,
    status: 401,
};
// Rolling credentials can be revalidated after the local deadline. This is not
// evidence of server revocation and must not be used to delete the saved cookie.
const ROLLING_DEADLINE: ApiError = ApiError {
    status: 0,
    ..EXPIRED
};
const STALE_DENIAL: ApiError = error("The session changed while the request was in progress.");

const fn error(message: &'static str) -> ApiError {
    ApiError {
        message,
        expired: false,
        status: 0,
    }
}

fn network_error(_: reqwest::Error) -> ApiError {
    NETWORK
}

fn lyric_network_error(error: reqwest::Error) -> ApiError {
    if crate::api_transport::is_transient_error(&error) {
        LYRIC_TRANSPORT_INTERRUPTED
    } else {
        NETWORK
    }
}

/// Validated exact canonical origin. Validation never resolves DNS.
#[derive(Clone, PartialEq, Eq)]
pub struct Origin(Url);

impl Origin {
    pub fn parse(input: &str) -> Result<Self, ApiError> {
        let input = input.trim();
        if input.is_empty()
            || input.len() > 2048
            || input.chars().any(|c| c.is_whitespace() || c.is_control())
            || input.contains(['\\', '@', '?', '#', '%'])
        {
            return Err(INVALID_ORIGIN);
        }
        // Inspect the raw path/authority BEFORE URL normalization. Otherwise a dot path,
        // numeric host alias, or backslash can silently become a different origin.
        let (scheme, rest) = input.split_once("://").ok_or(INVALID_ORIGIN)?;
        if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
            return Err(INVALID_ORIGIN);
        }
        let (authority, path) = rest.split_once('/').unwrap_or((rest, ""));
        if !path.is_empty() || authority.is_empty() {
            return Err(INVALID_ORIGIN);
        }
        let raw_host = if let Some(bracketed) = authority.strip_prefix('[') {
            let (host, suffix) = bracketed.split_once(']').ok_or(INVALID_ORIGIN)?;
            if !suffix.is_empty() && !valid_port_suffix(suffix) {
                return Err(INVALID_ORIGIN);
            }
            host
        } else {
            let (host, suffix) = authority.split_once(':').unwrap_or((authority, ""));
            if authority.contains(':') && !valid_port_suffix(&format!(":{suffix}")) {
                return Err(INVALID_ORIGIN);
            }
            host
        };
        let url = Url::parse(input).map_err(|_| INVALID_ORIGIN)?;
        if !url.username().is_empty() || url.password().is_some() || url.host_str().is_none() {
            return Err(INVALID_ORIGIN);
        }
        // Reject noncanonical numeric spellings even though WHATWG accepts forms such
        // as 127.1, 0177.0.0.1, 2130706433, and 0x7f000001.
        let numeric = match url.host() {
            Some(url::Host::Ipv4(ip)) => Some(IpAddr::V4(ip)),
            Some(url::Host::Ipv6(ip)) => Some(IpAddr::V6(ip)),
            _ => None,
        };
        if let Some(ip) = numeric {
            if raw_host != ip.to_string() || ip.is_unspecified() {
                return Err(INVALID_ORIGIN);
            }
        }
        Ok(Self(url))
    }

    /// No trailing slash; default ports are omitted and DNS names are canonicalized.
    pub fn as_str(&self) -> &str {
        self.0.as_str().strip_suffix('/').unwrap_or(self.0.as_str())
    }

    fn endpoint(&self, path: &str) -> Url {
        let mut url = self.0.clone();
        url.set_path(path);
        url
    }

    // Dynamic segments must be validated by the fixed-route callers before they reach this
    // helper (in particular, the URL library normalizes dot segments rather than encoding them).
    fn endpoint_segments(&self, segments: &[&str]) -> Result<Url, ApiError> {
        let mut url = self.0.clone();
        url.path_segments_mut()
            .map_err(|_| INVALID_INPUT)?
            .clear()
            .extend(segments.iter().copied());
        Ok(url)
    }
}

fn valid_port_suffix(suffix: &str) -> bool {
    suffix.strip_prefix(':').is_some_and(|port| {
        !port.is_empty()
            && port.bytes().all(|c| c.is_ascii_digit())
            && port.parse::<u16>().is_ok_and(|p| p != 0)
    })
}

/// Safe summary plus opaque credentials. Intentionally neither Debug nor Serialize.
/// Clones share revocation: a 401 or logout makes all clones unusable.
#[derive(Clone)]
pub struct Session {
    pub account_id: String,
    pub username: String,
    pub role: String,
    secrets: Arc<SessionSecrets>,
    retry_after: Option<crate::api_transport::Cooldown>,
}

impl Session {
    /// Nested manifest, bundle and audio reads share the scheduler's cooldown
    /// only on this transfer's private clone, not on the account credentials.
    pub(crate) fn observe_backpressure(&mut self, cooldown: crate::api_transport::Cooldown) {
        self.retry_after = Some(cooldown);
    }

    /// Whether the network credential is past its deadline or has been revoked.
    /// Local playback and storage must use `can_access_local` instead.
    pub fn is_expired(&self) -> bool {
        self.lifetime().check_live().is_err()
    }

    /// An explicitly offline session may access its account's local data past the
    /// cookie deadline. A server 401 or local logout still ends all access.
    pub fn can_access_local(&self) -> bool {
        let offline = self.is_offline();
        let lifetime = self.lifetime();
        lifetime.revocation.is_none() && (offline || !lifetime.deadline.elapsed())
    }

    #[cfg(test)]
    pub(crate) fn test_expire_without_revoking(&self) {
        self.lifetime().deadline.instant = Instant::now();
    }

    /// A current HTTP 401, not local expiry or an explicit local logout.
    #[cfg(test)]
    pub(crate) fn was_server_revoked(&self) -> bool {
        let lifetime = self.lifetime();
        lifetime.deadline.server_expires.is_some() && lifetime.revocation == Some(EXPIRED)
    }

    fn lifetime(&self) -> MutexGuard<'_, SessionLifetime> {
        self.secrets.lifetime.lock().unwrap()
    }

    pub(crate) fn same_grant(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.secrets, &other.secrets)
    }

    pub(crate) fn is_revoked(&self) -> bool {
        self.lifetime().revocation.is_some()
    }

    /// Retire local authority and every clone without opening transport.
    pub(crate) fn retire_local_grant(&self) -> bool {
        let _publication = crate::playlist_pin_store::PUBLICATION_GATE.lock().unwrap();
        let mut lifetime = self.lifetime();
        let was_revoked = lifetime.revocation.is_some();
        if !was_revoked {
            lifetime.revocation = Some(lifetime.deadline.local_expiry());
        }
        was_revoked
    }

    /// A session capability and every clone share the same explicit network mode.
    pub fn set_offline(&self, offline: bool) {
        // A cold local grant can only be replaced, never lifted into a network session.
        if self.is_local_only() {
            return;
        }
        // Serialize mode changes with the final pin rename, not its disk sync.
        let _publication = crate::playlist_pin_store::PUBLICATION_GATE.lock().unwrap();
        self.secrets.network.send_if_modified(|generation| {
            if (*generation & 1 != 0) == offline {
                return false;
            }
            *generation = generation.wrapping_add(1);
            true
        });
    }

    pub(crate) fn is_local_only(&self) -> bool {
        self.secrets.credentials.is_none()
    }

    fn cookie(&self) -> Result<&HeaderValue, ApiError> {
        Ok(&self.secrets.credentials.as_ref().ok_or(OFFLINE)?.cookie)
    }

    fn csrf(&self) -> Result<&HeaderValue, ApiError> {
        Ok(&self.secrets.credentials.as_ref().ok_or(OFFLINE)?.csrf)
    }

    pub fn is_offline(&self) -> bool {
        self.network_generation() & 1 != 0
    }

    fn network_generation(&self) -> u64 {
        *self.secrets.network.borrow()
    }

    /// Any change fences an already-open socket, even if the current mode is online again.
    /// Odd generations are offline; repeated calls with the same mode do not advance it.
    pub(crate) fn network_changes(&self) -> watch::Receiver<u64> {
        self.secrets.network.subscribe()
    }
}

struct SessionSecrets {
    owner: Arc<()>,
    account_id: String,
    network: watch::Sender<u64>,
    credentials: Option<NetworkCredentials>,
    lifetime: Mutex<SessionLifetime>,
}

struct NetworkCredentials {
    cookie: HeaderValue,
    csrf: HeaderValue,
}

#[derive(Clone, Copy)]
struct CredentialDeadline {
    instant: Instant,
    // The absolute server expiry is also the rolling credential version; two
    // publications of the same expiry must not rebase the monotonic deadline.
    server_expires: Option<OffsetDateTime>,
}

impl CredentialDeadline {
    fn elapsed(self) -> bool {
        Instant::now() >= self.instant
    }

    fn local_expiry(self) -> ApiError {
        if self.server_expires.is_some() {
            ROLLING_DEADLINE
        } else {
            EXPIRED
        }
    }
}

struct SessionLifetime {
    deadline: CredentialDeadline,
    revocation: Option<ApiError>,
}

impl SessionLifetime {
    fn check_live(&self) -> Result<(), ApiError> {
        self.check_revocation()?;
        if self.deadline.elapsed() {
            return Err(self.deadline.local_expiry());
        }
        Ok(())
    }

    fn check_revocation(&self) -> Result<(), ApiError> {
        self.revocation.map_or(Ok(()), Err)
    }

    fn apply_denial(&mut self, used: CredentialDeadline, error: ApiError) -> ApiError {
        if let Some(revocation) = self.revocation {
            return revocation;
        }
        if used.server_expires != self.deadline.server_expires {
            return STALE_DENIAL;
        }
        // Report a mismatch to the probe that found it, but subsequent uses
        // see an expired capability. An account mismatch is not an HTTP 401.
        self.revocation = Some(if error.status == 401 {
            EXPIRED
        } else {
            self.deadline.local_expiry()
        });
        error
    }

    fn extend(&mut self, candidate: CredentialDeadline) {
        debug_assert!(self.revocation.is_none());
        if self.deadline.server_expires.is_some()
            && candidate.server_expires > self.deadline.server_expires
            && candidate.instant > self.deadline.instant
            && !candidate.elapsed()
        {
            self.deadline = candidate;
        }
    }
}

/// Captures an online generation so even an offline-to-online transition
/// invalidates previously admitted work.
#[derive(Clone)]
pub(crate) struct NetworkFence {
    changes: watch::Receiver<u64>,
    generation: u64,
    offline_error: ApiError,
}

impl NetworkFence {
    fn new(session: &Session) -> Result<Self, ApiError> {
        Self::with_error(session, OFFLINE)
    }

    pub(crate) fn with_error(session: &Session, offline_error: ApiError) -> Result<Self, ApiError> {
        let mut changes = session.network_changes();
        let generation = *changes.borrow_and_update();
        if generation & 1 != 0 {
            return Err(offline_error);
        }
        Ok(Self {
            changes,
            generation,
            offline_error,
        })
    }

    pub(crate) fn check(&self) -> Result<(), ApiError> {
        if *self.changes.borrow() == self.generation {
            Ok(())
        } else {
            Err(self.offline_error)
        }
    }

    pub(crate) async fn changed(&mut self) -> ApiError {
        let _ = self.changes.changed().await;
        self.offline_error
    }

    async fn run<T>(
        mut self,
        operation: impl Future<Output = Result<T, ApiError>>,
    ) -> Result<T, ApiError> {
        tokio::select! {
            biased;
            error = self.changed() => Err(error),
            result = operation => {
                self.check()?;
                result
            }
        }
    }
}

/// Presentation metadata only. Private library paths and other server internals are discarded.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Item {
    pub id: String,
    pub name: String,
    pub kind: String,
    pub artists: String,
    /// Preserve structured credits for recordings with an explicit album owner.
    pub artist_credits: Vec<catalog::ArtistCredit>,
    pub album_artist: Option<catalog::ArtistCredit>,
    pub album_id: String,
    pub album_name: String,
    pub duration_ms: u64,
    pub has_audio: bool,
    pub track_number: u32,
    pub disc_number: u32,
}

#[derive(Clone, Copy)]
enum AudioRequest {
    Listening,
    Offline,
    OfflineBundle,
}

struct OfflineHeaders {
    deadline: tokio::time::Instant,
    preserve_not_found: bool,
}

impl AudioRequest {
    fn header_budget(self) -> Duration {
        match self {
            Self::Listening => REQUEST_TIMEOUT,
            Self::Offline | Self::OfflineBundle => OFFLINE_PREP_TIMEOUT,
        }
    }

    fn timeout_error(self) -> ApiError {
        match self {
            Self::Listening => NETWORK,
            Self::Offline | Self::OfflineBundle => api_auth::TRANSIENT_NETWORK,
        }
    }

    fn transport_error(self) -> fn(reqwest::Error) -> ApiError {
        match self {
            Self::Listening => network_error,
            Self::Offline | Self::OfflineBundle => api_auth::auth_probe_transport,
        }
    }
}

/// One full response from a single opened server representation. The length
/// is an integrity check, never a buffer size. Never resume this body by range.
pub(crate) struct AudioBody {
    response: Response,
    kind: AudioRequest,
    session: Session,
    fence: NetworkFence,
    remaining: u64,
    len: u64,
}

impl AudioBody {
    #[cfg(test)]
    pub(crate) fn test_stream(
        session: &Session,
        len: u64,
        chunks: impl futures_util::Stream<Item = Result<hyper::body::Bytes, std::io::Error>>
        + Send
        + 'static,
    ) -> Self {
        let response = hyper::Response::new(reqwest::Body::wrap_stream(chunks)).into();
        Self {
            response,
            kind: AudioRequest::Offline,
            session: session.clone(),
            fence: NetworkFence::new(session).unwrap(),
            remaining: len,
            len,
        }
    }

    pub(crate) fn len(&self) -> u64 {
        self.len
    }

    pub(crate) fn live(&self) -> Result<(), ApiError> {
        self.session.lifetime().check_live()?;
        self.fence.check()
    }

    pub(crate) async fn chunk(&mut self) -> Result<Option<hyper::body::Bytes>, ApiError> {
        self.live()?;
        let chunk = tokio::select! {
            biased;
            error = self.fence.changed() => return Err(error),
            chunk = tokio::time::timeout(BODY_STALL, self.response.chunk()) => {
                chunk.map_err(|_| self.kind.timeout_error())?.map_err(self.kind.transport_error())?
            },
        };
        self.live()?;
        match chunk.as_ref() {
            Some(bytes) => {
                self.remaining = self
                    .remaining
                    .checked_sub(bytes.len() as u64)
                    .ok_or(INVALID_RESPONSE)?;
            }
            None if self.remaining != 0 => return Err(INVALID_RESPONSE),
            None => (),
        }
        Ok(chunk)
    }
}

pub struct Api {
    origin: Origin,
    client: Option<Client>,
    audio_client: Option<Client>,
    identity: Arc<()>,
}

impl Api {
    pub fn new(origin: Origin) -> Result<Self, ApiError> {
        let builder = || {
            Client::builder()
                .use_rustls_tls()
                .https_only(origin.0.scheme() == "https")
                .redirect(reqwest::redirect::Policy::none())
                .retry(reqwest::retry::never())
                .no_proxy()
                .http1_only()
                .dns_resolver(Arc::new(crate::api_transport::SystemResolver))
                .connect_timeout(Duration::from_secs(5))
                // Disable reuse too: hyper can otherwise replay a request rejected by a
                // stale pooled HTTP/1 connection below reqwest's retry-policy layer.
                .pool_max_idle_per_host(0)
        };
        let init = |_| error("Unable to initialize secure networking.");
        let client = builder()
            .read_timeout(BODY_STALL)
            .timeout(REQUEST_TIMEOUT)
            .build()
            .map_err(init)?;
        // Audio has a header deadline and body idle deadline instead of a
        // total deadline, so continuous progress never expires the transfer.
        let audio_client = builder().build().map_err(init)?;
        Ok(Self {
            origin,
            client: Some(client),
            audio_client: Some(audio_client),
            identity: Arc::new(()),
        })
    }

    #[cfg(test)]
    pub(crate) fn test_session(&self) -> Session {
        self.test_session_with_deadline(Instant::now() + Duration::from_secs(60))
    }

    #[cfg(test)]
    pub(crate) fn test_session_with_deadline(&self, deadline: Instant) -> Session {
        self.test_session_for("synthetic", deadline)
    }

    #[cfg(test)]
    pub(crate) fn test_session_for(&self, account_id: &str, deadline: Instant) -> Session {
        Session {
            account_id: account_id.into(),
            username: "synthetic".into(),
            role: "admin".into(),
            retry_after: None,
            secrets: Arc::new(SessionSecrets {
                owner: self.identity.clone(),
                account_id: account_id.into(),
                network: watch::Sender::new(0),
                credentials: Some(NetworkCredentials {
                    cookie: HeaderValue::from_static("spofify_session=synthetic"),
                    csrf: HeaderValue::from_static("synthetic"),
                }),
                lifetime: Mutex::new(SessionLifetime {
                    deadline: CredentialDeadline {
                        instant: deadline,
                        server_expires: None,
                    },
                    revocation: None,
                }),
            }),
        }
    }

    /// Opens the configured origin's account socket. The framing worker must
    /// fence every use against session expiry and network changes.
    pub(crate) async fn account_upgrade(
        &self,
        session: &Session,
    ) -> Result<crate::socket::AccountUpgrade, ApiError> {
        use tokio_tungstenite::tungstenite::handshake::{client::generate_key, derive_accept_key};

        self.with_authenticated_network(session, async {
            let generation = session.network_generation();
            let request = self
                .request_with_method(
                    reqwest::Method::POST,
                    self.origin.endpoint("/api/me/player/connect"),
                )?
                .timeout(SOCKET_TIMEOUT)
                .header(header::COOKIE, session.cookie()?.clone())
                .header("X-CSRF-Token", session.csrf()?.clone())
                .header(header::CONTENT_TYPE, "application/json")
                .body("{}");
            let response = self
                .send_inner(
                    request,
                    Some(session),
                    false,
                    false,
                    api_auth::auth_probe_transport,
                    None,
                )
                .await?;
            if response.status() != 200 {
                return Err(INVALID_RESPONSE);
            }
            #[derive(Deserialize)]
            struct Ticket {
                ticket: String,
            }
            let Ticket { ticket } =
                decode_with(response, TICKET_BODY, api_auth::auth_probe_transport).await?;
            if !valid_lower_hex_32(&ticket) {
                return Err(INVALID_RESPONSE);
            }
            self.check_session(session)?;
            if generation & 1 != 0 || session.network_generation() != generation {
                return Err(OFFLINE);
            }

            // No ticket in the URL or upgrade headers: the framing worker sends it in hello.
            let key = generate_key();
            let expected_accept = derive_accept_key(key.as_bytes());
            let request = self
                .request_with_method(
                    reqwest::Method::GET,
                    self.origin.endpoint("/api/me/player/socket"),
                )?
                .timeout(SOCKET_TIMEOUT)
                .header(header::COOKIE, session.cookie()?.clone())
                .header(header::CONNECTION, "Upgrade")
                .header(header::UPGRADE, "websocket")
                .header("X-Spofify-Device-Kind", "desktop")
                .header("Spofify-Playback-Start", "1")
                .header(header::SEC_WEBSOCKET_VERSION, "13")
                .header(header::SEC_WEBSOCKET_KEY, key);
            let response = self
                .send_inner(
                    request,
                    Some(session),
                    false,
                    true,
                    api_auth::auth_probe_transport,
                    None,
                )
                .await?;
            if response.status() != reqwest::StatusCode::SWITCHING_PROTOCOLS {
                return Err(INVALID_RESPONSE);
            }
            validate_websocket_upgrade(&response, &expected_accept)?;
            let upgraded = tokio::time::timeout(SOCKET_TIMEOUT, response.upgrade())
                .await
                .map_err(|_| api_auth::TRANSIENT_NETWORK)?
                .map_err(api_auth::auth_probe_transport)?;
            Ok(crate::socket::AccountUpgrade { upgraded, ticket })
        })
        .await
    }

    /// Go pins the descriptor for this GET; Last-Modified is not an identity
    /// suitable for stitching ranges from multiple requests.
    pub(crate) async fn media(&self, session: &Session, id: &str) -> Result<AudioBody, ApiError> {
        // Match other authenticated resources: account capability and its
        // deadline take precedence over the mode fence and route validation.
        // open_audio separately retains the generation for body consumption.
        self.with_authenticated_network(session, async {
            let url = self.track_url(id, "audio")?;
            let body = self
                .open_audio(
                    session,
                    url,
                    "audio/*, application/octet-stream",
                    AudioRequest::Listening,
                )
                .await?;
            let media = content_type(&body.response)?;
            if !(media.starts_with("audio/") && media.len() > "audio/".len())
                && media != "application/octet-stream"
            {
                return Err(error("The server returned an unsupported audio response."));
            }
            Ok(body)
        })
        .await
    }

    async fn open_audio(
        &self,
        session: &Session,
        url: Url,
        accept: &str,
        kind: AudioRequest,
    ) -> Result<AudioBody, ApiError> {
        let fence = NetworkFence::new(session)?;
        let body_fence = fence.clone();
        fence
            .run(async {
                let response = self.send_audio_headers(session, url, accept, kind).await?;
                let headers = response.headers();
                if response.status() != 200
                    || headers.contains_key(header::CONTENT_ENCODING)
                    || headers.contains_key(header::TRANSFER_ENCODING)
                    || headers.contains_key(header::CONTENT_RANGE)
                {
                    return Err(INVALID_RESPONSE);
                }
                let len = single_header(headers, header::CONTENT_LENGTH)
                    .and_then(|v| v.to_str().ok()?.parse::<u64>().ok())
                    .filter(|n| *n != 0)
                    .ok_or(INVALID_RESPONSE)?;
                Ok(AudioBody {
                    response,
                    kind,
                    session: session.clone(),
                    fence: body_fence,
                    remaining: len,
                    len,
                })
            })
            .await
    }

    async fn send_audio_headers(
        &self,
        session: &Session,
        url: Url,
        accept: &str,
        kind: AudioRequest,
    ) -> Result<Response, ApiError> {
        let request = self
            .request_via(
                self.audio_client.as_ref().ok_or(OFFLINE)?,
                reqwest::Method::GET,
                url,
                accept,
            )?
            .header(header::COOKIE, session.cookie()?.clone());
        let deadline = tokio::time::Instant::now() + kind.header_budget();
        tokio::time::timeout_at(
            deadline,
            self.send_inner(
                request,
                Some(session),
                false,
                false,
                kind.transport_error(),
                (!matches!(kind, AudioRequest::Listening)).then_some(OfflineHeaders {
                    deadline,
                    preserve_not_found: matches!(kind, AudioRequest::OfflineBundle),
                }),
            ),
        )
        .await
        .map_err(|_| kind.timeout_error())?
    }

    /// Account identity for local data, not permission to send credentials. The
    /// immutable authenticated principal, not mutable display fields, defines the scope.
    pub(crate) fn authenticated_account<'a, 's>(
        &'a self,
        session: &'s Session,
    ) -> Result<(&'a str, &'s str), ApiError> {
        let account = self.bound_account(session)?;
        if !session.can_access_local() {
            return Err(EXPIRED);
        }
        Ok(account)
    }

    /// Compare identities across an authenticated transport replacement. A
    /// retired session still has a binding, but it grants no read or write access.
    pub(crate) fn bound_account<'a, 's>(
        &'a self,
        session: &'s Session,
    ) -> Result<(&'a str, &'s str), ApiError> {
        self.check_session_owner(session)?;
        Ok((self.origin.as_str(), &session.secrets.account_id))
    }

    /// One attempt only. The durable outbox, not the HTTP transport, owns retries.
    pub(crate) async fn post_play_receipt(
        &self,
        session: &Session,
        receipt: &crate::personal_cache::receipts::Receipt,
    ) -> Result<(), ApiError> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase", deny_unknown_fields)]
        struct Ack {
            event_id: String,
            received_at_ms: i64,
            #[serde(rename = "duplicate")]
            _duplicate: bool,
        }
        self.with_authenticated_network(session, async {
            let request = self
                .request_with_method(
                    reqwest::Method::POST,
                    self.origin.endpoint("/api/me/offline/v1/play-receipts"),
                )?
                .header(header::COOKIE, session.cookie()?.clone())
                .header("X-CSRF-Token", session.csrf()?.clone())
                .json(receipt);
            let ack: Ack = self.personal_send_bounded(session, request, 2048).await?;
            if ack.event_id != receipt.event_id || ack.received_at_ms < 0 {
                return Err(INVALID_RESPONSE);
            }
            Ok(())
        })
        .await
    }

    pub(crate) async fn history_recent(
        &self,
        session: &Session,
    ) -> Result<Vec<library::HistoryEntry>, ApiError> {
        self.with_authenticated_network(session, async {
            let request = self.history_recent_request(session)?;
            let envelope: crate::history_recent::Envelope =
                self.personal_send(session, request).await?;
            envelope.project(INVALID_RESPONSE)
        })
        .await
    }

    fn history_recent_request(&self, session: &Session) -> Result<RequestBuilder, ApiError> {
        self.history_request(session, crate::history_recent::PATH)
    }

    fn history_request(&self, session: &Session, path: &str) -> Result<RequestBuilder, ApiError> {
        Ok(self
            .request(self.origin.endpoint(path))?
            .header(header::CACHE_CONTROL, "no-cache, no-store")
            .header(header::COOKIE, session.cookie()?.clone()))
    }

    pub(crate) async fn history_week(
        &self,
        session: &Session,
        zone: &crate::history_calendar::Zone,
    ) -> Result<crate::history_calendar::WeekSnapshot, ApiError> {
        self.with_authenticated_network(session, async {
            let request = self
                .history_request(session, "/api/me/history/v1/week")?
                .query(&[("timeZone", zone.as_str())]);
            let wire: crate::history_calendar::WireWeek =
                self.personal_send(session, request).await?;
            wire.project().ok_or(INVALID_RESPONSE)
        })
        .await
    }

    pub(crate) async fn history_top(
        &self,
        session: &Session,
        period: &str,
        kind: crate::history_calendar::Kind,
        zone: &crate::history_calendar::Zone,
    ) -> Result<crate::history_calendar::Snapshot, ApiError> {
        use crate::history_calendar::WireTop;
        self.with_authenticated_network(session, async {
            let request = self.history_top_request(session, period, kind, zone)?;
            let wire = self.personal_send::<WireTop>(session, request).await?;
            if wire.artist_id.is_some() {
                return Err(INVALID_RESPONSE);
            }
            wire.project(period, kind, zone).ok_or(INVALID_RESPONSE)
        })
        .await
    }

    pub(crate) async fn artist_plays(
        &self,
        session: &Session,
        artist: &str,
    ) -> Result<crate::history_calendar::Snapshot, ApiError> {
        use crate::history_calendar::{Kind, WireTop, Zone};
        let zone = Zone::parse("UTC").expect("UTC is supported");
        self.with_authenticated_network(session, async {
            let request = self
                .history_top_request(session, "all", Kind::Tracks, &zone)?
                .query(&[("artistId", artist)]);
            let wire = self.personal_send::<WireTop>(session, request).await?;
            if wire.artist_id.as_deref() != Some(artist) {
                return Err(INVALID_RESPONSE);
            }
            wire.project("all", Kind::Tracks, &zone)
                .filter(|snapshot| snapshot.items.len() <= 5)
                .ok_or(INVALID_RESPONSE)
        })
        .await
    }

    fn history_top_request(
        &self,
        session: &Session,
        period: &str,
        kind: crate::history_calendar::Kind,
        zone: &crate::history_calendar::Zone,
    ) -> Result<RequestBuilder, ApiError> {
        use crate::history_calendar::{TOP_PATH, valid_period};
        if !valid_period(period) {
            return Err(INVALID_INPUT);
        }
        Ok(self.history_request(session, TOP_PATH)?.query(&[
            ("period", period),
            ("kind", kind.as_str()),
            ("timeZone", zone.as_str()),
        ]))
    }

    async fn personal_send<T: serde::de::DeserializeOwned>(
        &self,
        session: &Session,
        request: RequestBuilder,
    ) -> Result<T, ApiError> {
        self.personal_send_bounded(session, request, catalog::CATALOG_BODY)
            .await
    }

    async fn personal_send_bounded<T: serde::de::DeserializeOwned>(
        &self,
        session: &Session,
        request: RequestBuilder,
        bound: usize,
    ) -> Result<T, ApiError> {
        let transport = api_auth::auth_probe_transport;
        let response = self
            .send_inner(request, Some(session), false, false, transport, None)
            .await?;
        if response.status() != 200 {
            return Err(INVALID_RESPONSE);
        }
        tokio::time::timeout(BODY_STALL, decode_with(response, bound, transport))
            .await
            .map_err(|_| api_auth::TRANSIENT_NETWORK)?
    }

    pub(crate) async fn track_resource(
        &self,
        session: &Session,
        track_id: &str,
        resource: crate::media::TrackResource,
    ) -> Result<(String, Vec<u8>), ApiError> {
        self.with_authenticated_network(session, async {
            let request =
                self.track_request(session, track_id, resource.suffix(), resource.accept())?;
            self.fetch_media_resource(session, request, resource).await
        })
        .await
    }

    /// Missing artwork is ordinary; callers provide a static fallback.
    pub(crate) async fn catalog_artwork(
        &self,
        session: &Session,
        kind: catalog::CatalogKind,
        id: &str,
    ) -> Result<Option<(String, Vec<u8>)>, ApiError> {
        self.with_authenticated_network(session, async {
            if !valid_id(id) {
                return Err(INVALID_INPUT);
            }
            let resource = crate::media::TrackResource::Artwork;
            let url = self.origin.endpoint_segments(&[
                "api",
                "library",
                kind.plural(),
                id,
                resource.suffix(),
            ])?;
            let request = self
                .request_with_accept(reqwest::Method::GET, url, resource.accept())?
                .header(header::COOKIE, session.cookie()?.clone());
            match self.fetch_media_resource(session, request, resource).await {
                Ok(result) => Ok(Some(result)),
                Err(err) if err.status == 404 => Ok(None),
                Err(err) => Err(err),
            }
        })
        .await
    }

    /// Only 204 is an immutable absence. In particular a 404 may indicate a
    /// race with a newer personal snapshot, not an empty image for this key.
    pub(crate) async fn playlist_artwork(
        &self,
        session: &Session,
        id: &str,
        revision: u64,
        kind: library::ArtworkKind,
    ) -> Result<Option<Vec<u8>>, ApiError> {
        if revision == 0 || !catalog::derived_id(id) {
            return Err(INVALID_INPUT);
        }
        self.with_authenticated_network(session, async {
            let url = self.origin.endpoint_segments(&[
                "api",
                "me",
                "playlists",
                id,
                "artwork",
                &revision.to_string(),
                kind.path(),
            ])?;
            let fetch = async || {
                let request = self
                    .request_with_accept(reqwest::Method::GET, url.clone(), "image/png")?
                    .header(header::COOKIE, session.cookie()?.clone());
                let transport = api_auth::auth_probe_transport;
                let response = self
                    .send_inner(request, Some(session), false, false, transport, None)
                    .await?;
                match response.status().as_u16() {
                    204 => return Ok(None),
                    200 if content_type(&response)? == "image/png" => (),
                    _ => return Err(INVALID_RESPONSE),
                }
                let bytes = self
                    .resource_bytes(
                        session,
                        response,
                        library::MAX_PLAYLIST_ARTWORK,
                        INVALID_RESPONSE,
                        transport,
                    )
                    .await?;
                if bytes.is_empty() {
                    return Err(INVALID_RESPONSE);
                }
                Ok(Some(bytes))
            };
            for delay in [250, 750] {
                match fetch().await {
                    Err(e) if e.can_retry_offline_read() => {
                        tokio::time::sleep(Duration::from_millis(delay)).await
                    }
                    result => return result,
                }
            }
            fetch().await
        })
        .await
    }

    async fn fetch_media_resource(
        &self,
        session: &Session,
        request: RequestBuilder,
        resource: crate::media::TrackResource,
    ) -> Result<(String, Vec<u8>), ApiError> {
        let transport_error = if resource == crate::media::TrackResource::Lyrics {
            lyric_network_error
        } else {
            network_error
        };
        let response = self
            .send_inner(request, Some(session), false, false, transport_error, None)
            .await?;
        if response.status() != 200 {
            return Err(INVALID_RESPONSE);
        }
        let mime = content_type(&response)?;
        if !resource.accepts(&mime) {
            return Err(INVALID_RESPONSE);
        }
        let bytes = self
            .resource_bytes(
                session,
                response,
                resource.max_bytes(),
                INVALID_RESPONSE,
                transport_error,
            )
            .await?;
        if bytes.is_empty() {
            return Err(INVALID_RESPONSE);
        }
        Ok((mime, bytes))
    }

    /// The current per-track media descriptor, not a collection manifest.
    pub(crate) async fn offline_manifest(
        &self,
        session: &Session,
        track_id: &str,
    ) -> Result<Vec<u8>, ApiError> {
        self.offline_track_json(session, track_id, "media", OFFLINE_MEDIA_BODY)
            .await
    }

    /// None means the bundle route/representation is unavailable. Do not mask
    /// authentication, admission or authoritative transport failures with local data.
    pub(crate) async fn offline_bundle(
        &self,
        session: &Session,
        track_id: &str,
    ) -> Result<Option<Vec<u8>>, ApiError> {
        self.with_authenticated_network(session, async {
            let url = self.offline_track_url(track_id, "bundle")?;
            let response = match self
                .send_audio_headers(
                    session,
                    url,
                    "application/json",
                    AudioRequest::OfflineBundle,
                )
                .await
            {
                Ok(response) => response,
                Err(err) if matches!(err.status, 405 | 501) => return Ok(None),
                Err(err) => return Err(err),
            };
            tokio::time::timeout(BODY_STALL, async {
                if response.status() == 404 {
                    // A legacy router can return an untyped 404. The bundle route's
                    // typed denial is authoritative and must not reopen /media.
                    if content_type(&response).as_deref() == Ok("application/json") {
                        #[derive(Deserialize)]
                        struct OfflineDenial {
                            error: OfflineCode,
                        }
                        #[derive(Deserialize)]
                        struct OfflineCode {
                            code: String,
                        }
                        let failure = Self::response_error(404, false);
                        let body = self
                            .resource_bytes(
                                session,
                                response,
                                4096,
                                failure,
                                api_auth::auth_probe_transport,
                            )
                            .await?;
                        if serde_json::from_slice::<OfflineDenial>(&body)
                            .is_ok_and(|denial| denial.error.code == "MEDIA_UNAVAILABLE")
                        {
                            return Err(failure);
                        }
                    }
                    return Ok(None);
                }
                match self
                    .offline_json_body(session, response, crate::media::saved::MAX_BUNDLE)
                    .await
                {
                    Ok(body) => Ok(Some(body)),
                    Err(err) if err == INVALID_RESPONSE => Ok(None),
                    Err(err) => Err(err),
                }
            })
            .await
            .map_err(|_| api_auth::TRANSIENT_NETWORK)?
        })
        .await
    }

    async fn offline_track_json(
        &self,
        session: &Session,
        track_id: &str,
        resource: &'static str,
        bound: usize,
    ) -> Result<Vec<u8>, ApiError> {
        self.with_authenticated_network(session, async {
            let url = self.offline_track_url(track_id, resource)?;
            let response = self
                .send_audio_headers(session, url, "application/json", AudioRequest::Offline)
                .await?;
            tokio::time::timeout(BODY_STALL, self.offline_json_body(session, response, bound))
                .await
                .map_err(|_| api_auth::TRANSIENT_NETWORK)?
        })
        .await
    }

    /// Read one bounded manifest page for an album, artist, or personal playlist.
    pub(crate) async fn offline_collection_manifest(
        &self,
        session: &Session,
        resource: &str,
        id: &str,
        cursor: Option<&str>,
    ) -> Result<Vec<u8>, ApiError> {
        self.with_authenticated_network(session, async {
            match resource {
                "albums" | "artists" if valid_id(id) => (),
                "playlists" if catalog::derived_id(id) => (),
                _ => return Err(INVALID_INPUT),
            }
            if cursor.is_some_and(|value| !catalog::opaque_token(value, 4096)) {
                return Err(INVALID_INPUT);
            }
            let mut url = self
                .origin
                .endpoint_segments(&["api", "me", "offline", "v1", resource, id, "manifest"])?;
            {
                let mut query = url.query_pairs_mut();
                query.append_pair("limit", "20");
                if let Some(cursor) = cursor {
                    query.append_pair("cursor", cursor);
                }
            }
            if url.query().is_some_and(|query| query.len() > 8192) {
                return Err(INVALID_INPUT);
            }
            self.offline_json_bytes(session, url, OFFLINE_COLLECTION_BODY)
                .await
        })
        .await
    }

    /// Retrieve one pinned representation. Never follow the descriptor's downloadUrl;
    /// reconstruct the fixed route and query from independently validated values.
    pub(crate) async fn offline_audio(
        &self,
        session: &Session,
        id: &str,
        version: &str,
        content_type: &str,
        byte_length: u64,
    ) -> Result<AudioBody, ApiError> {
        self.with_authenticated_network(session, async {
            if !version
                .strip_prefix("sha256:")
                .is_some_and(valid_lower_hex_32)
                || !OFFLINE_AUDIO_TYPES.contains(&content_type)
                || byte_length == 0
            {
                return Err(INVALID_INPUT);
            }
            let mut url = self.offline_track_url(id, "audio")?;
            url.query_pairs_mut().append_pair("version", version);
            let body = self
                .open_audio(session, url, content_type, AudioRequest::Offline)
                .await?;
            let headers = body.response.headers();
            let etag = format!("\"{version}\"");
            if body.len() != byte_length
                || single_header(headers, header::CONTENT_TYPE).map(HeaderValue::as_bytes)
                    != Some(content_type.as_bytes())
                || single_header(headers, header::ETAG).map(HeaderValue::as_bytes)
                    != Some(etag.as_bytes())
            {
                return Err(INVALID_RESPONSE);
            }
            Ok(body)
        })
        .await
    }

    fn offline_track_url(&self, id: &str, suffix: &'static str) -> Result<Url, ApiError> {
        if !valid_id(id) {
            return Err(INVALID_INPUT);
        }
        self.origin
            .endpoint_segments(&["api", "me", "offline", "v1", "tracks", id, suffix])
    }

    async fn offline_json_bytes(
        &self,
        session: &Session,
        url: Url,
        bound: usize,
    ) -> Result<Vec<u8>, ApiError> {
        let request = self
            .request_with_method(reqwest::Method::GET, url)?
            .header(header::COOKIE, session.cookie()?.clone());
        let response = self
            .send_inner(
                request,
                Some(session),
                false,
                false,
                api_auth::auth_probe_transport,
                None,
            )
            .await?;
        self.offline_json_body(session, response, bound).await
    }

    async fn offline_json_body(
        &self,
        session: &Session,
        response: Response,
        bound: usize,
    ) -> Result<Vec<u8>, ApiError> {
        if response.status() != 200 || content_type(&response)? != "application/json" {
            return Err(INVALID_RESPONSE);
        }
        let bytes = self
            .resource_bytes(
                session,
                response,
                bound,
                INVALID_RESPONSE,
                api_auth::auth_probe_transport,
            )
            .await?;
        if bytes.is_empty() {
            return Err(INVALID_RESPONSE);
        }
        Ok(bytes)
    }

    fn track_request(
        &self,
        session: &Session,
        id: &str,
        suffix: &'static str,
        accept: &'static str,
    ) -> Result<RequestBuilder, ApiError> {
        self.check_session(session)?;
        let url = self.track_url(id, suffix)?;
        Ok(self
            .request_with_accept(reqwest::Method::GET, url, accept)?
            .header(header::COOKIE, session.cookie()?.clone()))
    }

    fn track_url(&self, id: &str, suffix: &'static str) -> Result<Url, ApiError> {
        if !valid_id(id) {
            return Err(INVALID_INPUT);
        }
        self.origin
            .endpoint_segments(&["api", "library", "tracks", id, suffix])
    }

    async fn resource_bytes(
        &self,
        session: &Session,
        mut response: Response,
        bound: usize,
        oversized: ApiError,
        transport_error: fn(reqwest::Error) -> ApiError,
    ) -> Result<Vec<u8>, ApiError> {
        self.check_session(session)?;
        if response.content_length().is_some_and(|n| n > bound as u64) {
            return Err(oversized);
        }
        let mut bytes = Vec::new();
        loop {
            self.check_session(session)?;
            let Some(chunk) = response.chunk().await.map_err(transport_error)? else {
                break;
            };
            if chunk.len() > bound - bytes.len() {
                return Err(oversized);
            }
            extend_bounded(&mut bytes, &chunk, bound);
        }
        self.check_session(session)?;
        Ok(bytes)
    }

    /// Revokes the local capability before awaiting I/O, even offline, on failure or on cancellation.
    pub async fn logout(&self, session: &Session) -> Result<(), ApiError> {
        self.check_session_owner(session)?;
        let fence = NetworkFence::new(session);
        let deadline = {
            let _publication = crate::playlist_pin_store::PUBLICATION_GATE.lock().unwrap();
            let mut lifetime = session.lifetime();
            lifetime.check_revocation()?;
            let deadline = lifetime.deadline;
            lifetime.revocation = Some(deadline.local_expiry());
            deadline
        };
        fence?
            .run(async {
                // Preserve the original ordinary-login deadline. Rolling credentials
                // may still be server-valid after the locally observed deadline.
                if deadline.server_expires.is_none() && deadline.elapsed() {
                    return Err(EXPIRED);
                }
                let request = self
                    .request(self.origin.endpoint("/api/auth/logout"))?
                    .header(header::COOKIE, session.cookie()?.clone())
                    .header("X-CSRF-Token", session.csrf()?.clone())
                    .header(header::CONTENT_TYPE, "application/json")
                    .body("{}");
                let response = self.send(request, None, false).await?;
                if response.status() != 204 {
                    return Err(INVALID_RESPONSE);
                }
                Ok(())
            })
            .await
    }

    /// Covers an entire operation, including response body consumption or a local-first
    /// online media lookup. An offline→online transition must cancel older work.
    pub(crate) async fn with_authenticated_network<T>(
        &self,
        session: &Session,
        operation: impl Future<Output = Result<T, ApiError>>,
    ) -> Result<T, ApiError> {
        self.check_session(session)?;
        NetworkFence::new(session)?
            .run(async {
                self.check_session(session)?;
                let result = operation.await?;
                self.check_session(session)?;
                Ok(result)
            })
            .await
    }

    fn check_session(&self, session: &Session) -> Result<(), ApiError> {
        self.check_session_owner(session)?;
        session.lifetime().check_live()
    }

    fn check_session_owner(&self, session: &Session) -> Result<(), ApiError> {
        // The API-instance capability prevents cross-origin/cross-client cookie or local scope reuse.
        if !Arc::ptr_eq(&self.identity, &session.secrets.owner) {
            return Err(error(
                "This session belongs to a different connection. Sign in again.",
            ));
        }
        Ok(())
    }

    fn request(&self, url: Url) -> Result<RequestBuilder, ApiError> {
        let method = if matches!(url.path(), "/api/auth/login" | "/api/auth/logout") {
            reqwest::Method::POST
        } else {
            reqwest::Method::GET
        };
        self.request_with_method(method, url)
    }

    fn request_with_method(
        &self,
        method: reqwest::Method,
        url: Url,
    ) -> Result<RequestBuilder, ApiError> {
        self.request_with_accept(method, url, "application/json")
    }

    fn request_with_accept(
        &self,
        method: reqwest::Method,
        url: Url,
        accept: &str,
    ) -> Result<RequestBuilder, ApiError> {
        self.request_via(self.client.as_ref().ok_or(OFFLINE)?, method, url, accept)
    }

    fn request_via(
        &self,
        client: &Client,
        method: reqwest::Method,
        url: Url,
        accept: &str,
    ) -> Result<RequestBuilder, ApiError> {
        if url.origin() != self.origin.0.origin()
            || !url.username().is_empty()
            || url.password().is_some()
        {
            return Err(error("Off-origin requests are not allowed."));
        }
        Ok(client
            .request(method, url)
            .header(header::ORIGIN, self.origin.as_str())
            .header(header::ACCEPT, accept))
    }

    async fn send(
        &self,
        request: RequestBuilder,
        session: Option<&Session>,
        login: bool,
    ) -> Result<Response, ApiError> {
        self.send_inner(request, session, login, false, network_error, None)
            .await
    }

    async fn send_inner(
        &self,
        request: RequestBuilder,
        session: Option<&Session>,
        login: bool,
        upgrading: bool,
        transport_error: fn(reqwest::Error) -> ApiError,
        offline_headers: Option<OfflineHeaders>,
    ) -> Result<Response, ApiError> {
        let (client, request) = request.build_split();
        let mut request = request.map_err(transport_error)?;
        let token_list =
            request.method() == reqwest::Method::GET && request.url().path() == tokens::PATH;
        // The preview POST is a read. Never replay any other POST, including saves.
        let read = request.method() == reqwest::Method::GET
            || request.method() == reqwest::Method::POST
                && request.url().path() == library::PREVIEW_PATH;
        let mut fence = match session {
            Some(session) if !login && !upgrading && read => Some(NetworkFence::new(session)?),
            _ => None,
        };
        let mut attempt = 0;
        let mut remaining = crate::api_transport::BUSY_WAIT_BUDGET;
        loop {
            let next = fence.as_ref().and_then(|_| request.try_clone());
            let response = self
                .send_once(
                    async { client.execute(request).await },
                    session,
                    fence.as_ref().map(|fence| fence.generation),
                    transport_error,
                )
                .await?;
            let status = response.status();
            if status.is_success()
                || status == 404
                    && offline_headers
                        .as_ref()
                        .is_some_and(|headers| headers.preserve_not_found)
                || upgrading
                    && session.is_some()
                    && status == reqwest::StatusCode::SWITCHING_PROTOCOLS
            {
                return Ok(response);
            }
            // Publish the floor *before* a cancellable GET sleep. A new mode
            // or intent may drop this request, but cannot undo the response.
            if matches!(status.as_u16(), 429 | 503)
                && let Some(slot) = session.and_then(|s| s.retry_after.as_ref())
                && let Some(delay) =
                    crate::api_transport::retry_after(response.headers(), OffsetDateTime::now_utc())
                && !delay.is_zero()
            {
                slot.extend(tokio::time::Instant::now(), delay);
            }
            if (status.as_u16() == 429 || token_list && status.as_u16() == 503)
                && let (Some(next), Some(fence)) = (next, fence.as_mut())
                && let Some(delay) =
                    crate::api_transport::busy_retry_delay(response.headers(), attempt, remaining)
            {
                // An offline header deadline must not cut the 429 sleep and
                // turn it into a transient timeout the pin worker can retry.
                let wake = tokio::time::Instant::now() + delay;
                if offline_headers
                    .as_ref()
                    .is_none_or(|headers| wake <= headers.deadline)
                {
                    // Do not drain an untrusted error body, or hold the response across the wait.
                    drop(response);
                    tokio::select! {
                        biased;
                        error = fence.changed() => return Err(error),
                        _ = tokio::time::sleep_until(wake) => (),
                    }
                    request = next;
                    remaining -= delay;
                    attempt += 1;
                    continue;
                }
            }
            return Err(Self::response_error(status.as_u16(), login));
        }
    }

    async fn send_once(
        &self,
        request: impl Future<Output = Result<Response, reqwest::Error>>,
        session: Option<&Session>,
        expected_generation: Option<u64>,
        transport_error: fn(reqwest::Error) -> ApiError,
    ) -> Result<Response, ApiError> {
        let request_scope = if let Some(session) = session {
            self.check_session_owner(session)?;
            let generation = session.secrets.network.borrow();
            if *generation & 1 != 0
                || expected_generation.is_some_and(|expected| expected != *generation)
            {
                return Err(OFFLINE);
            }
            let lifetime = session.lifetime();
            lifetime.check_live()?;
            Some((session, *generation, lifetime.deadline))
        } else {
            None
        };
        let response = request.await.map_err(transport_error)?;
        let status = response.status();
        if let Some((session, generation, used)) = request_scope {
            let _publication = (status == 401)
                .then(|| crate::playlist_pin_store::PUBLICATION_GATE.lock().unwrap());
            // Keep the mode fence held through publication or revocation.
            let current = session.secrets.network.borrow();
            if *current != generation {
                // A response already observed at the first online→offline
                // fence must retire the same credential before we can save
                // local authority. Never reuse results across a full cycle.
                if status == 401 && *current == generation.wrapping_add(1) {
                    return Err(session.lifetime().apply_denial(used, EXPIRED));
                }
                return Err(OFFLINE);
            }
            let mut lifetime = session.lifetime();
            if status == 401 {
                // Before checking local expiry: this denial may be authoritative
                // even if the captured deadline elapsed while it was in flight.
                return Err(lifetime.apply_denial(used, EXPIRED));
            }
            lifetime.check_live()?;
            if used.server_expires.is_some()
                && (status.is_success() || status == 304)
                && let Ok(next) = self.rolling_publication(session, response.headers())
            {
                lifetime.extend(next);
            }
        }
        Ok(response)
    }

    fn response_error(status: u16, login: bool) -> ApiError {
        let mapped = match status {
            401 if login => error("Invalid username or password."),
            401 => EXPIRED,
            403 => error("The server refused this request. Check your account permissions."),
            404 => error("This item is no longer available."),
            409 => error("The item changed on the server. Refresh and try again."),
            429 if login => error("Sign-in is temporarily unavailable."),
            429 => error("The server is temporarily busy."),
            300..=399 => {
                error("The server redirected the request. Enter its direct origin instead.")
            }
            500..=599 => error("The server is temporarily unavailable."),
            _ => error("The server could not complete the request."),
        };
        ApiError { status, ..mapped }
    }
}

fn validate_websocket_upgrade(response: &Response, expected_accept: &str) -> Result<(), ApiError> {
    let headers = response.headers();
    let connection_upgrade = headers.get_all(header::CONNECTION).iter().any(|value| {
        value.to_str().is_ok_and(|value| {
            value
                .split(',')
                .any(|token| token.trim_ascii().eq_ignore_ascii_case("upgrade"))
        })
    });
    if response.version() != reqwest::Version::HTTP_11
        || !connection_upgrade
        || !single_header(headers, header::UPGRADE)
            .is_some_and(|v| v.as_bytes().eq_ignore_ascii_case(b"websocket"))
        // RFC 6455: the server cannot select a subprotocol the client did not offer.
        || headers.contains_key(header::SEC_WEBSOCKET_PROTOCOL)
        || single_header(headers, header::SEC_WEBSOCKET_ACCEPT).map(HeaderValue::as_bytes)
            != Some(expected_accept.as_bytes())
        || headers.contains_key(header::SEC_WEBSOCKET_EXTENSIONS)
        || headers.contains_key(header::CONTENT_LENGTH)
        || headers.contains_key(header::TRANSFER_ENCODING)
    {
        return Err(INVALID_RESPONSE);
    }
    Ok(())
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SessionSummary {
    account_id: String,
    username: String,
    role: String,
    csrf_token: String,
}

fn session_cookie_name(origin: &Origin) -> &'static str {
    if origin.0.scheme() == "https" {
        "__Host-spofify_session"
    } else {
        "spofify_session"
    }
}

fn session_cookie(
    origin: &Origin,
    headers: &header::HeaderMap,
) -> Result<(HeaderValue, Instant), ApiError> {
    let (header, cookie) = parse_session_cookie(origin, headers)?;
    // Max-Age takes precedence over Expires for ordinary login, per RFC 6265.
    let seconds = if let Some(age) = cookie.max_age() {
        age.whole_seconds()
    } else if let Some(Expiration::DateTime(expires)) = cookie.expires() {
        (expires - cookie::time::OffsetDateTime::now_utc()).whole_seconds()
    } else {
        return Err(INVALID_RESPONSE);
    };
    if seconds <= 0 {
        return Err(INVALID_RESPONSE);
    }
    // A monotonic deadline prevents clock rollback from resurrecting an expired token.
    let deadline = Instant::now()
        .checked_add(Duration::from_secs(seconds as u64))
        .ok_or(INVALID_RESPONSE)?;
    Ok((header, deadline))
}

/// Accept only one session cookie and require it to be a host-only root cookie.
fn parse_session_cookie<'a>(
    origin: &Origin,
    headers: &'a header::HeaderMap,
) -> Result<(HeaderValue, Cookie<'a>), ApiError> {
    let secure = origin.0.scheme() == "https";
    let expected = session_cookie_name(origin);
    let mut candidate = None;
    let mut total = 0;
    for (count, header) in headers.get_all(header::SET_COOKIE).iter().enumerate() {
        total += header.as_bytes().len();
        if count >= 16 || total > 8192 {
            return Err(INVALID_RESPONSE);
        }
        let raw = header.to_str().map_err(|_| INVALID_RESPONSE)?;
        let name = raw
            .split(';')
            .next()
            .and_then(|s| s.split_once('='))
            .map(|(name, _)| name.trim());
        if !matches!(name, Some("spofify_session" | "__Host-spofify_session")) {
            continue;
        }
        if candidate.is_some() || name != Some(expected) {
            return Err(INVALID_RESPONSE);
        }
        let cookie = Cookie::parse(raw).map_err(|_| INVALID_RESPONSE)?;
        let mut attrs = HashSet::new();
        for attr in raw.split(';').skip(1) {
            let (name, value) = attr
                .trim()
                .split_once('=')
                .map_or((attr.trim(), None), |(n, v)| (n.trim(), Some(v.trim())));
            let name = name.to_ascii_lowercase();
            if name.is_empty() || !attrs.insert(name.clone()) {
                return Err(INVALID_RESPONSE);
            }
            match name.as_str() {
                "domain" => return Err(INVALID_RESPONSE), // Even Domain=the-exact-host is not host-only.
                "path" if value != Some("/") => return Err(INVALID_RESPONSE),
                "httponly" | "secure" if value.is_some() => return Err(INVALID_RESPONSE),
                "max-age" if value.is_none_or(|v| v.parse::<i64>().is_err()) => {
                    return Err(INVALID_RESPONSE);
                }
                "expires" if !matches!(cookie.expires(), Some(Expiration::DateTime(_))) => {
                    return Err(INVALID_RESPONSE);
                }
                _ => {}
            }
        }
        let value = cookie.value();
        if cookie.name() != expected
            || !valid_session_cookie_value(value)
            || !attrs.contains("path")
            || cookie.path() != Some("/")
            || cookie.domain().is_some()
            || cookie.http_only() != Some(true)
            || cookie.secure().unwrap_or(false) != secure
        {
            return Err(INVALID_RESPONSE);
        }
        let mut header =
            HeaderValue::from_str(&format!("{expected}={value}")).map_err(|_| INVALID_RESPONSE)?;
        header.set_sensitive(true);
        candidate = Some((header, cookie));
    }
    candidate.ok_or(INVALID_RESPONSE)
}

fn valid_session_cookie_value(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 512
        && value
            .bytes()
            .all(|b| matches!(b, 0x21 | 0x23..=0x2b | 0x2d..=0x3a | 0x3c..=0x5b | 0x5d..=0x7e))
}

fn single_header(headers: &header::HeaderMap, name: header::HeaderName) -> Option<&HeaderValue> {
    let values = headers.get_all(name);
    let mut values = values.iter();
    let value = values.next()?;
    values.next().is_none().then_some(value)
}

fn content_type(response: &Response) -> Result<String, ApiError> {
    single_header(response.headers(), header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.split(';').next())
        .map(|s| s.trim().to_ascii_lowercase())
        .ok_or(INVALID_RESPONSE)
}

async fn decode<T: serde::de::DeserializeOwned>(
    response: Response,
    bound: usize,
) -> Result<T, ApiError> {
    decode_with(response, bound, |_| NETWORK).await
}

async fn decode_with<T: serde::de::DeserializeOwned>(
    mut response: Response,
    bound: usize,
    read_error: fn(reqwest::Error) -> ApiError,
) -> Result<T, ApiError> {
    let media = content_type(&response)?;
    if media != "application/json"
        && !(media.starts_with("application/") && media.ends_with("+json"))
    {
        return Err(INVALID_RESPONSE);
    }
    if response.content_length().is_some_and(|n| n > bound as u64) {
        return Err(INVALID_RESPONSE);
    }
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(read_error)? {
        if chunk.len() > bound - body.len() {
            return Err(INVALID_RESPONSE);
        }
        extend_bounded(&mut body, &chunk, bound);
    }
    serde_json::from_slice(&body).map_err(|_| INVALID_RESPONSE)
}

// Callers check the bound first. Cap allocation growth as well as payload length.
fn extend_bounded(bytes: &mut Vec<u8>, chunk: &[u8], bound: usize) {
    let needed = bytes.len() + chunk.len();
    if needed > bytes.capacity() {
        let capacity = needed.max(bytes.capacity().saturating_mul(2)).min(bound);
        bytes.reserve_exact(capacity - bytes.len());
    }
    bytes.extend_from_slice(chunk);
}

fn valid_text(text: &str, bound: usize) -> bool {
    !text.trim().is_empty() && text.len() <= bound && !text.chars().any(char::is_control)
}

fn valid_id(id: &str) -> bool {
    valid_text(id, 512) && id.trim() == id && id != "." && id != ".."
}

fn valid_lower_hex_32(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::{catalog::*, *};
    use std::{
        collections::VecDeque,
        io::{Read, Write},
        net::TcpListener,
        sync::atomic::{AtomicBool, Ordering},
        thread::{self, JoinHandle},
    };

    mod auth {
        include!("api_auth_tests.rs");
    }

    mod play_receipts {
        use super::*;
        include!("api_play_receipt_tests.rs");
    }

    mod tokens_api {
        use super::*;
        include!("api_tokens_tests.rs");
    }

    mod calendar {
        use super::*;
        include!("api_history_calendar_tests.rs");
    }

    mod rules {
        use super::*;
        include!("api_rule_tests.rs");
    }

    const SUMMARY: &str = r#"{"accountId":"a1","username":"listener","role":"user","csrfToken":"csrf-secret","futureField":true}"#;
    const VALID_COOKIE: &str =
        "spofify_session=cookie-secret; Path=/; HttpOnly; Max-Age=3600; SameSite=Lax";
    const ALBUM_ID: &str = "A & B/é%";
    const ALBUM_TRACKS: &str = r#"{"items":[{"id":"track/1% ?#","name":"First track","kind":"track","artists":[{"id":"ar1","name":"Artist One"},{"id":"","name":"Guest Artist"}],"albumId":"A & B/é%","albumName":"Album One","hasAudio":true,"libraryPath":"/private/synthetic/never-expose.flac","durationMs":123000,"trackNumber":2,"coverage":{"tracks":1,"inLibrary":1,"albums":0}}],"total":1,"offset":0,"limit":20,"revision":42}"#;

    async fn browse(api: &Api, session: &Session) -> Result<CatalogPage, ApiError> {
        api.album_tracks(session, ALBUM_ID, PageRequest::default())
            .await
    }

    #[derive(Clone, Debug)]
    struct Recorded {
        first_line: String,
        headers: Vec<(String, String)>,
        body: Vec<u8>,
    }

    impl Recorded {
        fn header(&self, name: &str) -> Option<&str> {
            self.headers
                .iter()
                .find(|(n, _)| n.eq_ignore_ascii_case(name))
                .map(|(_, v)| v.as_str())
        }
    }

    /// Owned loopback fixture: finite requests/reads, joined on every exit (including panic).
    pub(crate) struct Wire {
        origin: Origin,
        requests: Arc<Mutex<Vec<Recorded>>>,
        stop: Arc<AtomicBool>,
        task: Option<JoinHandle<()>>,
    }

    impl Wire {
        pub(crate) fn new(responses: Vec<Vec<u8>>) -> Self {
            Self::with_responder(responses, |_, response| response)
        }

        fn with_responder(
            responses: Vec<Vec<u8>>,
            mut prepare: impl FnMut(&Recorded, Vec<u8>) -> Vec<u8> + Send + 'static,
        ) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            listener.set_nonblocking(true).unwrap();
            let origin =
                Origin::parse(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
            let requests = Arc::new(Mutex::new(Vec::new()));
            let stop = Arc::new(AtomicBool::new(false));
            let saved = requests.clone();
            let stopping = stop.clone();
            let task = thread::spawn(move || {
                let mut responses: VecDeque<_> = responses.into();
                let deadline = Instant::now() + Duration::from_secs(10);
                while !stopping.load(Ordering::SeqCst) && Instant::now() < deadline {
                    let (mut stream, _) = match listener.accept() {
                        Ok(pair) => pair,
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(2));
                            continue;
                        }
                        Err(_) => break,
                    };
                    stream
                        .set_read_timeout(Some(Duration::from_millis(250)))
                        .unwrap();
                    stream
                        .set_write_timeout(Some(Duration::from_millis(250)))
                        .unwrap();
                    let mut bytes = Vec::new();
                    let mut chunk = [0u8; 16 * 1024];
                    let mut parsed = None;
                    // Accept bounded mutation requests plus HTTP headers.
                    while bytes.len() <= 64 * 1024 + 8192 && !stopping.load(Ordering::SeqCst) {
                        let size = match stream.read(&mut chunk) {
                            Ok(0) | Err(_) => break,
                            Ok(n) => n,
                        };
                        bytes.extend_from_slice(&chunk[..size]);
                        if let Some(end) = bytes.windows(4).position(|w| w == b"\r\n\r\n") {
                            let text = String::from_utf8_lossy(&bytes[..end]);
                            let mut lines = text.split("\r\n");
                            let first_line = lines.next().unwrap().to_owned();
                            let headers: Vec<_> = lines
                                .filter_map(|l| l.split_once(':'))
                                .map(|(k, v)| (k.to_owned(), v.trim().to_owned()))
                                .collect();
                            let length: usize = headers
                                .iter()
                                .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
                                .map(|(_, v)| v.parse().unwrap())
                                .unwrap_or(0);
                            if bytes.len() >= end + 4 + length {
                                parsed = Some(Recorded {
                                    first_line,
                                    headers,
                                    body: bytes[end + 4..end + 4 + length].to_vec(),
                                });
                                break;
                            }
                        }
                    }
                    if let Some(request) = parsed {
                        // Empty response deliberately simulates disconnection after the request.
                        let response = responses
                            .pop_front()
                            .unwrap_or_else(|| reply(500, &[], "unexpected extra request"));
                        let response = prepare(&request, response);
                        let mut saved = saved.lock().unwrap();
                        saved.push(request);
                        if saved.len() >= 32 {
                            break;
                        }
                        drop(saved);
                        let response = if response == b"STALL" {
                            thread::sleep(Duration::from_secs(1));
                            // Without the client deadline this request would succeed, not hit EOF.
                            json(ALBUM_TRACKS)
                        } else {
                            response
                        };
                        let _ = stream.write_all(&response);
                    }
                }
            });
            Self {
                origin,
                requests,
                stop,
                task: Some(task),
            }
        }

        pub(crate) fn api(&self) -> Api {
            Api::new(self.origin.clone()).unwrap()
        }
        pub(crate) fn request_count(&self) -> usize {
            self.requests.lock().unwrap().len()
        }
        fn recorded(&self) -> Vec<Recorded> {
            self.requests.lock().unwrap().clone()
        }
    }

    impl Drop for Wire {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::SeqCst);
            if let Some(task) = self.task.take() {
                task.join().unwrap();
            }
        }
    }

    fn reply(status: u16, headers: &[(&str, &str)], body: &str) -> Vec<u8> {
        let mut raw = format!(
            "HTTP/1.1 {status} Test\r\nContent-Length: {}\r\nConnection: close\r\n",
            body.len()
        );
        for (k, v) in headers {
            raw.push_str(&format!("{k}: {v}\r\n"));
        }
        raw.push_str("\r\n");
        raw.push_str(body);
        raw.into_bytes()
    }

    pub(crate) fn json(body: &str) -> Vec<u8> {
        reply(200, &[("Content-Type", "application/json")], body)
    }
    #[tokio::test]
    async fn history_recent_uses_exact_authenticated_get_and_checks_the_complete_envelope() {
        let missing = serde_json::json!({"id":"missing-event", "playedAt":"2026-06-10T10:00:00.123456789Z",
            "metadataMissing":true, "track":{"kind":"track","id":"missing-track", "hasAudio":false,
            "coverage":{"tracks":0,"inLibrary":0,"albums":0}}});
        let display = serde_json::json!({"id":"display-event", "playedAt":"2026-06-10T10:00:00.123456788Z",
            "track":{"kind":"track","id":"display-track", "name":"Song", "hasAudio":false,
            "coverage":{"tracks":0,"inLibrary":0,"albums":0}}});
        let project = |value| {
            serde_json::from_value::<crate::history_recent::Envelope>(value)
                .map_err(|_| INVALID_RESPONSE)?
                .project(INVALID_RESPONSE)
        };
        let origin = Origin::parse("http://127.0.0.1:12345").unwrap();
        let api = Api::new(origin.clone()).unwrap();
        let session = api.test_session();
        let foreign = Api::new(origin.clone()).unwrap().test_session();
        assert!(api.history_recent(&foreign).await.is_err());
        session.set_offline(true);
        assert_eq!(api.history_recent(&session).await.unwrap_err(), OFFLINE);
        session.set_offline(false);
        let request = api
            .history_recent_request(&session)
            .unwrap()
            .build()
            .unwrap();
        assert_eq!(request.method(), reqwest::Method::GET);
        assert_eq!(
            request.url().as_str(),
            "http://127.0.0.1:12345/api/me/history/v1/recent"
        );
        assert_eq!(request.headers()[header::ORIGIN], origin.as_str());
        assert_eq!(
            request.headers()[header::COOKIE],
            "spofify_session=synthetic"
        );
        assert!(request.body().is_none());
        let entries =
            project(serde_json::json!({"items":[missing.clone(), display.clone()]})).unwrap();
        assert_eq!(entries[0].played_at, "2026-06-10T10:00:00.123456789Z");
        assert_eq!(entries[0].origin, None);
        assert!(entries[0].metadata_missing);
        let page = crate::pages::recent(&entries);
        assert_eq!(page.rows.len(), 2);
        assert!(page.rows.iter().all(|row| !row.playable));
        assert_eq!(page.rows[0].title, "Unavailable track");
        assert_eq!(page.rows[1].title, "Song");
        for invalid in [
            serde_json::json!({"items":[display.clone(), missing]}),
            serde_json::json!({"items":[display.clone(), display.clone()]}),
            serde_json::json!({"items":vec![display; 101]}),
            serde_json::json!({"items":[],"more":false}),
        ] {
            assert_eq!(project(invalid).unwrap_err(), INVALID_RESPONSE);
        }
        assert!(project(serde_json::json!({"items":[]})).unwrap().is_empty());
    }

    #[tokio::test]
    #[ignore = "requires scripts/acceptance/history_recent.py --synthetic-only disposable profile"]
    async fn synthetic_history_recent_reader() {
        use crate::{
            desk::Access, history_recent::Reader, pages::Route, personal_bridge::PersonalHub,
        };
        use serde_json::json;
        let private = std::env::current_dir().unwrap();
        assert_eq!(
            std::path::PathBuf::from(std::env::var_os("XDG_DATA_HOME").unwrap()),
            private.join("data")
        );
        assert_eq!(
            std::env::var_os("SPOFIFY_HISTORY_RECENT_SYNTHETIC").as_deref(),
            Some(std::ffi::OsStr::new("1"))
        );
        let item = |event, track, nanos: u32| {
            json!({
                "id":event,"playedAt":format!("2026-06-10T10:00:00.{nanos:09}Z"),
                "track":{"kind":"track","id":track,"name":"Song","hasAudio":true,
                "coverage":{"tracks":1,"inLibrary":1,"albums":0}},
            })
        };
        let first = item("first", "track-a", 8);
        let second = item("second", "track-a", 9);
        let distinct = item("third", "track-b", 7);
        let mut detached = serde_json::from_value::<library::WireHistory>(distinct.clone())
            .unwrap()
            .project()
            .unwrap();
        detached.origin = Some("online".into());
        let mut local_only = detached.clone();
        local_only.origin = Some("offline".into());
        local_only.track.id = "track-local-only".into();
        let good = serde_json::from_value::<crate::history_recent::Envelope>(
            json!({"items":[second.clone(), distinct]}),
        )
        .unwrap()
        .project(INVALID_RESPONSE)
        .unwrap();
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let release = Arc::new(tokio::sync::Notify::new());
        let fetch = {
            let calls = calls.clone();
            let release = release.clone();
            move |_: Access| {
                let request = calls.fetch_add(1, Ordering::SeqCst) + 1;
                let release = release.clone();
                let good = good.clone();
                async move {
                    match request {
                        1 | 8 => Err(Api::response_error(404, false)),
                        2 => Ok(Vec::new()),
                        3 => Ok(good),
                        4..=6 => Err(Api::response_error(503, false)),
                        7 => {
                            release.notified().await;
                            Ok(good)
                        }
                        _ => panic!("unexpected Recent request {request}"),
                    }
                }
            }
        };
        let wait_for = async |count| {
            tokio::time::timeout(Duration::from_secs(5), async {
                while calls.load(Ordering::SeqCst) < count {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .unwrap();
        };
        let hub = PersonalHub::default();
        // A clock refusal retains the real outbox row through every refresh.
        let wire = Wire::new(vec![reply(422, &[], "")]);
        let api = Arc::new(wire.api());
        let session = api.test_session();
        let access = Access {
            api,
            session,
            epoch: 1,
            offline: false,
            personal: hub.access(),
        };
        let epoch = Arc::new(1.into());
        hub.bind_cache(Some(&access), &epoch);
        hub.begin(1, 1);
        let snapshot = || {
            hub.receive(
                1,
                1,
                serde_json::from_value(json!({"snapshot":{
                    "playlists":[], "recent":[second.clone(),first.clone()],
                }}))
                .unwrap(),
            )
            .unwrap()
        };
        snapshot();
        let view = || access.personal.cached_page(1, &Route::History).unwrap();
        assert_eq!(view().rows.len(), 1);
        let mut reader = Reader::default();
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        reader.update_with(Some(&access), fetch.clone());
        wait_for(1).await;
        assert_eq!(view().rows.len(), 1);
        let before = access.personal.read(|status, _| status);
        snapshot();
        wait_for(2).await;
        assert!(view().rows.is_empty());
        access
            .personal
            .read(|_, replica| assert_eq!(replica.snapshot().unwrap().recent.len(), 2));
        assert_eq!(
            access
                .personal
                .observed(before, &crate::personal_bridge::Effect::ClearHistory),
            None
        );
        // Neither visit is in the socket tail. Distinct tracks ensure track
        // dedup cannot conceal a resurrection. REST supersedes the legacy
        // row but must not remove pending evidence from another origin.
        use crate::personal_cache::receipts::{Origin as PlayOrigin, Pending, Qualification};
        hub.record_local(1, detached.clone());
        hub.record_play(
            1,
            Pending::new(
                local_only.id,
                PlayOrigin::Offline,
                Qualification {
                    occurred_at_ms: 1_781_085_600_000,
                    progressed_ms: 30_001,
                },
                local_only.track,
            ),
        );
        let matched = crate::pages::RowKey::HistoryEvent("online:third".into());
        let surviving = crate::pages::RowKey::HistoryEvent("offline:third".into());
        let assert_both_visits = |page: &crate::pages::Page| {
            assert!(
                page.rows
                    .iter()
                    .any(|row| row.key == matched && row.id == "track-b")
            );
            assert!(
                page.rows
                    .iter()
                    .any(|row| row.key == surviving && row.id == "track-local-only")
            );
        };
        let before_fetch = view();
        assert_eq!(before_fetch.rows.len(), 2);
        assert_both_visits(&before_fetch);
        // Coalesce the local and accepted snapshot changes into one fresh read.
        for _ in 0..5 {
            snapshot();
        }
        wait_for(3).await;
        tokio::time::timeout(Duration::from_secs(2), async {
            while view().rows.len() != 3 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        let good_page = view();
        assert_both_visits(&good_page);
        hub.record_local(1, detached); // Cannot re-stage a known REST occurrence.
        hub.flush_cache().await;
        let offline_hub = PersonalHub::default();
        let offline_api = Arc::new(Api::new(access.api.origin.clone()).unwrap());
        let offline_session = offline_api.test_session();
        offline_session.set_offline(true);
        let offline_access = Access {
            epoch: 1,
            api: offline_api,
            session: offline_session,
            offline: true,
            personal: offline_hub.access(),
        };
        offline_hub.bind_cache(Some(&offline_access), &epoch);
        let cold_page = crate::desk::cached_local_page(&offline_access, &Route::History)
            .await
            .unwrap();
        assert_eq!(
            cold_page.rows.iter().map(|r| &r.key).collect::<Vec<_>>(),
            good_page.rows.iter().map(|r| &r.key).collect::<Vec<_>>()
        );
        assert!(cold_page.local_audio && cold_page.rows.iter().all(|r| !r.playable));
        let other_hub = PersonalHub::default();
        let mut other = offline_access.clone();
        other.session = other.api.test_session();
        Arc::get_mut(&mut other.session.secrets).unwrap().account_id = "other-synthetic".into();
        other.session.set_offline(true);
        other.personal = other_hub.access();
        other_hub.bind_cache(Some(&other), &epoch);
        assert!(other.personal.cached_page(1, &Route::History).is_none());
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(calls.load(Ordering::SeqCst), 3);
        snapshot();
        wait_for(6).await;
        assert_eq!(view(), good_page);
        // Do not infer either clear or mutation confirmation from absence.
        // A known clear arrives as an accepted legacy remove-all delta here.
        snapshot();
        wait_for(7).await;
        hub.receive(
            1,
            1,
            serde_json::from_value(json!({"change":{"recent":{
                "removed":[{"id":"second"},{"id":"first"}]
            }}}))
            .unwrap(),
        )
        .unwrap();
        let assert_local_only = |page: &crate::pages::Page| {
            assert!(
                !page.rows.iter().any(|row| row.key == matched),
                "REST-confirmed detached event resurfaced after clear"
            );
            assert_eq!(page.rows.len(), 1);
            assert_eq!(page.rows[0].key, surviving);
            assert_eq!(page.rows[0].id, "track-local-only");
        };
        assert_local_only(&view());
        release.notify_one();
        wait_for(8).await;
        assert_local_only(&view());
        access.session.set_offline(true);
        let mut offline = access.clone();
        offline.offline = true;
        reader.update_with(Some(&offline), fetch);
        tokio::time::sleep(Duration::from_millis(350)).await;
        assert_eq!(calls.load(Ordering::SeqCst), 8);
        hub.flush_cache().await;
        let reopened = PersonalHub::default();
        let reopened_access = Access {
            personal: reopened.access(),
            ..offline_access
        };
        reopened.bind_cache(Some(&reopened_access), &epoch);
        let reopened_page = crate::desk::cached_local_page(&reopened_access, &Route::History)
            .await
            .unwrap();
        assert_local_only(&reopened_page);
    }

    fn login_reply() -> Vec<u8> {
        reply(
            200,
            &[
                ("Content-Type", "application/json"),
                ("Set-Cookie", VALID_COOKIE),
            ],
            SUMMARY,
        )
    }

    #[tokio::test]
    async fn search_kind_scopes_the_ranking_and_its_cursor() {
        use crate::{
            desk::Access,
            pages::{self, Route, SearchRoute},
        };
        use serde_json::json;

        for kind in [CatalogKind::Track, CatalogKind::Album, CatalogKind::Artist] {
            let item = |index, kind: CatalogKind| {
                json!({"kind":kind, "id":format!("hit-{index}"), "name":"Night",
                    "hasAudio":kind == CatalogKind::Track,
                    "coverage":{"tracks":1,"inLibrary":1,"albums":1}})
            };
            let batch = |items: Vec<serde_json::Value>, next: Option<&str>| {
                json(
                    &json!({"items":items, "resultCount":PAGE_SIZE + 1, "nextCursor":next,
                    "expiresAt":"2026-05-01T12:00:00Z"})
                    .to_string(),
                )
            };
            let other = if kind == CatalogKind::Track {
                CatalogKind::Album
            } else {
                CatalogKind::Track
            };
            let wire = Wire::new(vec![
                batch(
                    (0..PAGE_SIZE).map(|i| item(i, kind)).collect(),
                    Some("next"),
                ),
                batch(vec![item(PAGE_SIZE, kind)], None),
                batch(vec![item(PAGE_SIZE, other)], None),
            ]);
            let api = Arc::new(wire.api());
            let access = Access {
                epoch: 1,
                session: api.test_session(),
                api,
                offline: false,
                personal: Default::default(),
            };
            let route = Route::Search(SearchRoute {
                query: "night train".into(),
                kind: Some(kind),
            });
            let prefix = pages::load(&access, &route).await.unwrap();
            assert!(prefix.more);
            assert_eq!(prefix.subtitle, format!("{} results", PAGE_SIZE + 1));
            let all = Route::Search("night train".into());
            assert_eq!(
                failure(pages::load_next(&access, &all, &prefix).await).status,
                409
            );
            assert_eq!(wire.request_count(), 1);
            let mut page = prefix.clone();
            pages::load_next(&access, &route, &prefix)
                .await
                .unwrap()
                .commit(&mut page)
                .unwrap();
            assert!(!page.more);
            assert_eq!(page.rows.len(), PAGE_SIZE as usize + 1);
            assert_eq!(page.rows.last().unwrap().id, format!("hit-{PAGE_SIZE}"));
            assert!(page.rows.iter().all(|row| row.kind == kind.singular()));
            let reads = wire.recorded();
            assert_eq!(
                reads[0].first_line,
                format!(
                    "GET /search?query=night+train&limit={PAGE_SIZE}&kind={} HTTP/1.1",
                    kind.singular()
                )
            );
            assert_eq!(reads[1].first_line, "GET /search?cursor=next HTTP/1.1");
            // A continuation of the same prefix cannot silently mix in another kind.
            assert_eq!(
                failure(pages::load_next(&access, &route, &prefix).await).status,
                409
            );
        }
    }

    // Follow the Go web test artist/album identities (libraryHandlerFixture) and both
    // role projections (listening.go / library.go). The search item is the
    // positive ListeningItem projection: no self credit, no albumId, no audio.
    // Extend the fixture with an ID-only guest, which catalog.go's upsertArtist
    // and replaceArtists persist and library.go projects without filling a name.
    #[tokio::test]
    async fn go_indexed_artist_opens_role_specific_detail_and_bounded_releases() {
        use crate::{
            desk::Access,
            pages::{self, Route},
            replica::{Replica, Trail},
        };
        use serde_json::json;

        let artist = json!({"kind":"artist","id":"root","name":"Björk","hasAudio":false,
            "coverage":{"tracks":2,"inLibrary":1,"albums":1}});
        let coverage = json!({"tracks":2,"inLibrary":1,"albums":1});
        for role in ["user", "admin"] {
            let mut detail = artist.clone();
            // Library's artist coverage includes the additional unsaved
            // summary release; indexed coverage counts only actual memberships.
            detail["coverage"]["albums"] = json!(2);
            let mut album = json!({"kind":"album","id":"album","name":"Vespertine",
                "artists":[{"id":"root","name":"Björk"},{"id":"guest-record","name":""}],
                "albumType":"album","releaseDate":"2001-08-27","relation":"release",
                "hasAudio":false,"coverage":coverage.clone()});
            let mut track = json!({"kind":"track","id":"one","name":"Hidden Place",
                "artists":[{"id":"root","name":"Björk"}],"albumId":"album","albumName":"Vespertine",
                "durationMs":180000,"discNumber":1,"trackNumber":1,"hasAudio":true,
                "coverage":{"tracks":1,"inLibrary":1,"albums":0}});
            if role == "admin" {
                for (item, status, incomplete, complete) in [
                    (&mut detail, "partial", 2, false),
                    (&mut album, "partial", 1, true),
                    (&mut track, "complete", 0, true),
                ] {
                    item.as_object_mut().unwrap().remove("hasAudio");
                    item["tracked"] = json!(true);
                    item["coverage"]["status"] = json!(status);
                    item["coverage"]["completeAlbums"] = json!(0);
                    item["coverage"]["incompleteAlbums"] = json!(incomplete);
                    item["coverage"]["metadataComplete"] = json!(complete);
                }
                track["libraryPath"] = json!("/recorded/synthetic-track.flac");
            }
            let releases = json(
                &json!({"items":[album.clone()],"limit":20,"offset":0,"total":1,"revision":43})
                    .to_string(),
            );
            let scoped = json(&json!({"artistId":"root","period":"all","kind":"tracks","timeZone":"UTC",
                "asOf":"2026-03-01T00:00:00Z","totalPlays":2,"items":[{"id":"one","name":"Hidden Place",
                "plays":2,"item":{"id":"one","kind":"track","name":"Hidden Place","hasAudio":true,
                "coverage":{"tracks":1,"inLibrary":1,"albums":0}}}]}).to_string());
            let wire = Wire::with_responder(
                vec![
                    json(
                        &json!({"items":[artist.clone()],"resultCount":1,
                    "expiresAt":"2026-05-01T12:00:00.123456789Z"})
                        .to_string(),
                    ),
                    json(&json!({"item":detail,"revision":42}).to_string()),
                    Vec::new(),
                    Vec::new(), // Concurrent release and personal ranking reads.
                    json(&json!({"item":album,"revision":43}).to_string()),
                    json(
                        &json!({"items":[track],"limit":20,"offset":0,"total":1,"revision":43})
                            .to_string(),
                    ),
                ],
                move |request, response| {
                    if request.first_line.starts_with("GET /api/me/history/") {
                        scoped.clone()
                    } else if request
                        .first_line
                        .starts_with("GET /api/library?kind=albums")
                    {
                        releases.clone()
                    } else {
                        response
                    }
                },
            );
            let api = Arc::new(wire.api());
            let mut session = api.test_session();
            session.role = role.into();
            let access = Access {
                epoch: 1,
                api,
                session,
                offline: false,
                personal: Default::default(),
            };
            let history = Route::History;
            let history_page = Arc::new(pages::load(&access, &history).await.unwrap());
            assert!(history_page.rows.is_empty());
            assert!(!history_page.status.is_empty());
            let query = Route::Search("Björk".into());
            let search = Arc::new(pages::load(&access, &query).await.unwrap());
            let hit = &search.rows[0];
            assert!(hit.music.credits.is_empty());
            assert_eq!(hit.title, "Björk");
            let target = hit.route.clone().unwrap();
            assert_eq!(target, Route::Artist("root".into()));
            let page = pages::load(&access, &target).await.unwrap();
            assert_eq!(page.title, "Björk");
            assert_eq!(page.subtitle, "1 available song");
            assert_eq!(page.artist_play_rows, 1);
            assert_eq!(page.rows.len(), 2);
            assert_eq!(page.rows[0].detail, "2 plays");
            assert!(page.rows[0].playable);
            assert!(!page.more);
            assert!(page.rows[1].music.credits[1].name.is_empty()); // Presentation supplies the label.
            assert_eq!(
                page.rows[1].music.credits[1].target,
                Some(Route::Artist("guest-record".into()))
            );
            let release = page.rows[1].route.clone().unwrap();
            assert_eq!(release, Route::Album("album".into()));
            let album = pages::load(&access, &release).await.unwrap();
            assert_eq!(album.title, "Vespertine");
            assert_eq!(album.music.credits[0].target, Some(target.clone()));
            assert!(
                album.music.album.is_none(),
                "album has no redundant self link"
            );
            let recording = &album.rows[0];
            assert!(recording.route.is_none());
            assert_eq!(
                recording.music.album.as_ref().unwrap().target,
                Some(release.clone())
            );
            assert_eq!(
                recording
                    .playback
                    .as_ref()
                    .unwrap()
                    .context()
                    .unwrap()
                    .info_route(),
                release
            );
            assert!(!format!("{recording:?}").contains("/recorded/"));

            let mut trail = Trail::default();
            let mut replica = Replica::default();
            replica.put(history.clone(), history_page.clone());
            replica.put(query.clone(), search.clone());
            trail.visit(&history, &query);
            trail.visit(&query, &target);
            trail.visit(&target, &release);
            assert_eq!(trail.pop(), Some(target));
            let restored_query = trail.pop().unwrap();
            assert_eq!(restored_query, query);
            assert!(Arc::ptr_eq(
                &replica.get(&restored_query).unwrap().0,
                &search
            ));
            assert_eq!(trail.pop(), Some(history.clone()));
            assert!(Arc::ptr_eq(
                &replica.get(&history).unwrap().0,
                &history_page
            ));

            let mut reads = wire.recorded();
            reads[2..4].sort_by(|a, b| a.first_line.cmp(&b.first_line));
            assert_eq!(
                reads
                    .iter()
                    .map(|r| r.first_line.as_str())
                    .collect::<Vec<_>>(),
                [
                    "GET /search?query=Bj%C3%B6rk&limit=20 HTTP/1.1",
                    "GET /api/library/artists/root HTTP/1.1",
                    "GET /api/library?kind=albums&scope=all&availability=in-library&limit=20&offset=0&artistId=root&releaseGroup=all HTTP/1.1",
                    "GET /api/me/history/v1/top?period=all&kind=tracks&timeZone=UTC&artistId=root HTTP/1.1",
                    "GET /api/library/albums/album HTTP/1.1",
                    "GET /api/library?kind=tracks&scope=all&availability=in-library&limit=20&offset=0&albumId=album HTTP/1.1",
                ]
            );
        }
    }

    // Avoid requiring Debug on the intentionally opaque Session type.
    fn failure<T>(result: Result<T, ApiError>) -> ApiError {
        match result {
            Err(error) => error,
            Ok(_) => panic!("Unexpected API success"),
        }
    }

    #[tokio::test]
    async fn network_fence_preserves_operation_error_across_offline_round_trip() {
        let api = Api::new(Origin::parse("https://fixture.invalid").unwrap()).unwrap();
        let session = api.test_session();
        let offline = error("Collection operation interrupted.");
        let fence = NetworkFence::with_error(&session, offline).unwrap();
        let mut copy = fence.clone();
        assert_eq!(fence.check(), Ok(()));
        // Change modes within one poll so only the post-operation check can catch it.
        let result = fence
            .run(async {
                session.set_offline(true);
                assert_eq!(
                    failure(NetworkFence::with_error(&session, offline)),
                    offline
                );
                session.set_offline(false);
                Ok(())
            })
            .await;
        assert_eq!(result, Err(offline));
        assert_eq!(copy.check(), Err(offline));
        let changed = tokio::time::timeout(Duration::from_secs(1), copy.changed())
            .await
            .expect("a completed mode round trip still invalidates the old fence");
        assert_eq!(changed, offline);
        assert!(NetworkFence::with_error(&session, offline).is_ok());
    }

    #[tokio::test]
    async fn explicit_offline_blocks_authenticated_io_and_logout_still_revokes() {
        let wire = Wire::new(vec![]);
        let api = wire.api();
        let session = api.test_session();
        let mut clone = session.clone();
        clone.account_id = "different-display-account".into();
        let changes = session.network_changes();
        clone.set_offline(true);
        assert!(session.is_offline());
        assert_eq!(*changes.borrow(), 1);
        clone.set_offline(true);
        assert_eq!(*changes.borrow(), 1);
        assert_eq!(
            api.authenticated_account(&clone).unwrap(),
            (wire.origin.as_str(), "synthetic")
        );
        assert_eq!(failure(browse(&api, &session).await), OFFLINE);
        assert_eq!(failure(api.media(&session, "track").await), OFFLINE);
        assert_eq!(failure(api.account_upgrade(&session).await), OFFLINE);
        assert_eq!(failure(api.logout(&clone).await), OFFLINE);
        assert!(session.is_expired());
        assert!(wire.recorded().is_empty());
    }

    #[tokio::test]
    async fn expired_cookie_keeps_only_the_explicit_offline_local_capability() {
        let wire = Wire::new(vec![]);
        let api = wire.api();
        let foreign = wire.api();
        let session = api.test_session_with_deadline(Instant::now());
        let clone = session.clone();

        assert!(session.is_expired());
        assert!(!clone.can_access_local());
        assert_eq!(failure(api.authenticated_account(&clone)), EXPIRED);
        session.set_offline(true);
        assert!(session.is_expired());
        assert!(clone.can_access_local());
        assert_eq!(
            api.authenticated_account(&clone).unwrap(),
            (wire.origin.as_str(), "synthetic")
        );
        assert!(foreign.authenticated_account(&clone).is_err());
        assert!(api.media(&clone, "track").await.is_err());

        clone.set_offline(false);
        assert!(session.is_expired());
        assert!(!session.can_access_local());
        assert_eq!(failure(api.authenticated_account(&session)), EXPIRED);
        assert_eq!(failure(browse(&api, &session).await), EXPIRED);
        assert_eq!(failure(api.account_upgrade(&session).await), EXPIRED);

        session.set_offline(true);
        assert!(session.can_access_local());
        assert_eq!(failure(api.logout(&clone).await), OFFLINE);
        assert!(!session.can_access_local());
        assert_eq!(failure(api.authenticated_account(&session)), EXPIRED);
        assert!(wire.recorded().is_empty());
    }

    #[tokio::test]
    async fn server_401_stays_revoked_in_explicit_offline_mode() {
        let wire = Wire::new(vec![reply(401, &[], "synthetic denial")]);
        let api = wire.api();
        let session = api.test_session();
        let clone = session.clone();
        assert!(clone.can_access_local());
        assert_eq!(failure(browse(&api, &session).await), EXPIRED);
        clone.set_offline(true);
        assert!(session.is_expired());
        assert!(!session.can_access_local());
        assert_eq!(failure(api.authenticated_account(&session)), EXPIRED);
        assert_eq!(wire.recorded().len(), 1);
    }

    #[tokio::test]
    async fn offline_online_cycle_disposes_an_in_flight_response() {
        let api = Api::new(Origin::parse("http://127.0.0.1").unwrap()).unwrap();
        let session = api.test_session();
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (response_tx, response_rx) = tokio::sync::oneshot::channel();
        let ongoing = api.with_authenticated_network(&session, async {
            started_tx.send(()).unwrap();
            response_rx.await.map_err(|_| NETWORK)
        });
        let cycle = async {
            started_rx.await.unwrap();
            session.set_offline(true);
            session.set_offline(false);
            let _ = response_tx.send("old response");
        };
        let (result, ()) = tokio::join!(ongoing, cycle);
        assert_eq!(failure(result), OFFLINE);
        assert!(!session.is_offline());
        assert_eq!(
            api.with_authenticated_network(&session, async { Ok("new response") })
                .await
                .unwrap(),
            "new response"
        );
    }

    #[tokio::test]
    async fn playlist_artwork_uses_scoped_get_and_only_204_means_absent() {
        use library::ArtworkKind::{Banner, Cover};
        let png = [("Content-Type", "image/png")];
        let wire = Wire::new(vec![
            reply(503, &[], ""),
            reply(200, &png, "image"),
            reply(204, &[], ""),
            reply(404, &[], ""),
            reply(200, &[("Content-Type", "image/jpeg")], "image"),
            reply(206, &png, "partial"),
            reply(200, &png, ""),
            reply(200, &png, &"x".repeat(library::MAX_PLAYLIST_ARTWORK + 1)),
        ]);
        let api = wire.api();
        let session = api.test_session();
        let fetch = |kind| api.playlist_artwork(&session, "my-mix", 13, kind);
        assert!(
            api.playlist_artwork(&session, "my-mix", 0, Cover)
                .await
                .is_err()
        );
        assert!(
            api.playlist_artwork(&session, "a/b", 13, Cover)
                .await
                .is_err()
        );
        session.set_offline(true);
        assert!(fetch(Cover).await.is_err());
        assert!(
            api.playlist_artwork(&wire.api().test_session(), "my-mix", 13, Cover)
                .await
                .is_err()
        );
        assert_eq!(wire.request_count(), 0);
        session.set_offline(false);
        assert_eq!(fetch(Cover).await.unwrap().unwrap(), b"image");
        assert_eq!(fetch(Banner).await.unwrap(), None);
        assert_eq!(fetch(Banner).await.unwrap_err().status, 404);
        for _ in 0..4 {
            assert_eq!(fetch(Banner).await.unwrap_err(), INVALID_RESPONSE);
        }
        let calls = wire.recorded();
        assert_eq!(calls.len(), 8);
        for (i, request) in calls.iter().enumerate() {
            let kind = if i < 2 { "cover" } else { "banner" };
            assert_eq!(
                request.first_line,
                format!("GET /api/me/playlists/my-mix/artwork/13/{kind} HTTP/1.1")
            );
            assert_eq!(request.header("accept"), Some("image/png"));
            assert_eq!(request.header("cookie"), Some("spofify_session=synthetic"));
            assert_eq!(request.header("x-csrf-token"), None);
        }
    }

    #[tokio::test]
    async fn track_lyrics_classify_interrupted_transport_without_retrying_malformed_http() {
        use crate::media::TrackResource::Lyrics;

        let wire = Wire::new(vec![
            Vec::new(), // Disconnect before sending headers.
            b"not an HTTP status\r\n\r\n".to_vec(),
            b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 20\r\nConnection: close\r\n\r\n{".to_vec(),
        ]);
        let api = wire.api();
        let session = api.test_session();
        for retryable in [true, false, true] {
            let error = failure(api.track_resource(&session, "track", Lyrics).await);
            assert_eq!(error.is_retryable_lyric_transport_failure(), retryable);
        }
        assert_eq!(wire.recorded().len(), 3); // The API itself never replays.
    }

    #[tokio::test]
    async fn offline_metadata_classifies_transport_for_the_outer_pin_budget() {
        let wire = Wire::new(vec![Vec::new(), b"not an HTTP status\r\n\r\n".to_vec()]);
        let api = wire.api();
        let session = api.test_session();
        for retryable in [true, false] {
            let error = failure(api.offline_manifest(&session, "track").await);
            assert_eq!(error.status, 0);
            assert_eq!(error.can_retry_offline_read(), retryable);
            assert_eq!(
                matches!(
                    crate::collections::pin_failure(error),
                    crate::collections::PinFailure::Transient
                ),
                retryable
            );
        }
        assert_eq!(wire.recorded().len(), 2);
    }

    #[tokio::test]
    async fn offline_header_budget_does_not_cut_a_longer_retry_after() {
        let wire = Wire::new(vec![reply(429, &[("Retry-After", "3")], "busy")]);
        let api = wire.api();
        let session = api.test_session();
        let request = api
            .request_with_method(
                reqwest::Method::GET,
                api.offline_track_url("track", "media").unwrap(),
            )
            .unwrap()
            .header(header::COOKIE, session.cookie().unwrap().clone());
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        let result = tokio::time::timeout_at(
            deadline,
            api.send_inner(
                request,
                Some(&session),
                false,
                false,
                api_auth::auth_probe_transport,
                Some(OfflineHeaders {
                    deadline,
                    preserve_not_found: false,
                }),
            ),
        )
        .await
        .expect("deadline must not interrupt a 429 cooldown");
        let error = failure(result);
        assert_eq!(error.status, 429);
        assert!(!error.can_retry_offline_read());
        assert_eq!(wire.recorded().len(), 1);
    }

    #[tokio::test]
    async fn track_resources_encode_segments_and_enforce_type_status_and_chunk_bounds() {
        use crate::media::TrackResource::{Artwork, Lyrics, Waveform};

        let oversized = "x".repeat(Waveform.max_bytes() + 1);
        let chunked = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n{:x}\r\n{oversized}\r\n0\r\n\r\n",
            oversized.len()
        );
        let wire = Wire::new(vec![
            reply(
                200,
                &[("Content-Type", "Image/PNG; charset=binary")],
                "image",
            ),
            reply(200, &[("Content-Type", "image/svg+xml")], "image"),
            reply(
                200,
                &[
                    ("Content-Type", "application/json"),
                    ("Content-Type", "application/json"),
                ],
                "{}",
            ),
            chunked.into_bytes(),
            reply(206, &[("Content-Type", "application/json")], "{}"),
            reply(401, &[], "synthetic error"),
        ]);
        let api = wire.api();
        let session = api.test_session();
        assert_eq!(
            api.track_resource(&session, "x/y% ?#", Artwork)
                .await
                .unwrap(),
            ("image/png".into(), b"image".to_vec())
        );
        for resource in [Artwork, Lyrics, Waveform, Lyrics] {
            assert_eq!(
                failure(api.track_resource(&session, "id", resource).await),
                INVALID_RESPONSE
            );
        }
        assert_eq!(
            failure(api.track_resource(&session, "..", Lyrics).await),
            INVALID_INPUT
        );
        assert_eq!(
            failure(api.track_resource(&session, "id", Lyrics).await),
            EXPIRED
        );
        assert!(session.is_expired());
        let requests = wire.recorded();
        assert_eq!(requests.len(), 6);
        assert_eq!(
            requests[0].first_line,
            "GET /api/library/tracks/x%2Fy%25%20%3F%23/artwork HTTP/1.1"
        );
        assert_eq!(requests[0].header("accept"), Some("image/png, image/jpeg"));
        assert_eq!(
            requests[3].first_line,
            "GET /api/library/tracks/id/waveform HTTP/1.1"
        );
        assert!(requests.iter().all(|request| {
            request.header("cookie") == Some("spofify_session=synthetic")
                && request.header("origin") == Some(wire.origin.as_str())
                && request.header("x-csrf-token").is_none()
        }));
    }

    #[tokio::test]
    async fn catalog_artwork_uses_typed_routes_and_only_404_is_absence() {
        use catalog::CatalogKind::{Album, Artist, Track};
        let oversized = format!(
            "HTTP/1.1 200 Test\r\nContent-Length: {}\r\nContent-Type: image/png\r\nConnection: close\r\n\r\n",
            2 * 1024 * 1024 + 1
        );
        let wire = Wire::new(vec![
            reply(200, &[("Content-Type", "image/jpeg")], "jpeg"),
            reply(404, &[], "no cover"),
            oversized.into_bytes(),
            reply(403, &[], "forbidden"),
        ]);
        let api = wire.api();
        let session = api.test_session();
        assert_eq!(
            api.catalog_artwork(&session, Album, "al%?").await.unwrap(),
            Some(("image/jpeg".into(), b"jpeg".to_vec()))
        );
        assert_eq!(
            api.catalog_artwork(&session, Artist, "ar").await.unwrap(),
            None
        );
        assert_eq!(
            failure(api.catalog_artwork(&session, Track, "tr").await),
            INVALID_RESPONSE
        );
        assert_eq!(
            failure(api.catalog_artwork(&session, Artist, "ar").await).status,
            403
        );
        let requests = wire.recorded();
        assert_eq!(
            requests[0].first_line,
            "GET /api/library/albums/al%25%3F/artwork HTTP/1.1"
        );
        assert_eq!(
            requests[1].first_line,
            "GET /api/library/artists/ar/artwork HTTP/1.1"
        );
        assert_eq!(
            requests[2].first_line,
            "GET /api/library/tracks/tr/artwork HTTP/1.1"
        );
        assert_eq!(requests[2].header("accept"), Some("image/png, image/jpeg"));
    }

    async fn fixture_audio(mut body: AudioBody) -> Vec<u8> {
        assert!(body.len() < 1024);
        let mut bytes = Vec::new();
        while let Some(chunk) = body.chunk().await.unwrap() {
            bytes.extend_from_slice(&chunk);
        }
        bytes
    }

    #[tokio::test]
    async fn offline_bundle_is_bounded_and_only_marks_unavailable_representations() {
        let wire = Wire::new(vec![
            json(r#"{"media":{},"content":{}}"#),
            reply(404, &[], "endpoint missing"),
            reply(200, &[("Content-Type", "text/plain")], "incompatible"),
            json(&"x".repeat(crate::media::saved::MAX_BUNDLE + 1)),
            reply(403, &[], "denied"),
            reply(409, &[], "media changed"),
            reply(429, &[("Retry-After", "60")], "admission busy"),
            reply(503, &[], "temporarily unavailable"),
            reply(401, &[], "no grant"),
        ]);
        let api = wire.api();
        let session = api.test_session();
        let id = "track% ?#";
        assert_eq!(
            api.offline_bundle(&session, id).await.unwrap().unwrap(),
            br#"{"media":{},"content":{}}"#
        );
        for _ in 0..3 {
            assert_eq!(api.offline_bundle(&session, id).await.unwrap(), None);
        }
        for status in [403, 409, 429, 503, 401] {
            assert_eq!(
                failure(api.offline_bundle(&session, id).await).status,
                status
            );
        }
        assert!(failure(api.offline_bundle(&session, id).await).expired);
        let requests = wire.recorded();
        assert_eq!(requests.len(), 9);
        for request in &requests {
            assert_eq!(
                request.first_line,
                "GET /api/me/offline/v1/tracks/track%25%20%3F%23/bundle HTTP/1.1"
            );
            assert_eq!(request.header("accept"), Some("application/json"));
            assert!(request.header("cookie").is_some());
        }
    }

    #[tokio::test]
    async fn offline_bundle_typed_absence_is_authoritative_but_legacy_absence_reads_media() {
        use crate::offline::{Error, OfflineStore};
        use std::{fs, os::unix::fs::DirBuilderExt};

        let root = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        fs::DirBuilder::new().mode(0o700).create(&root).unwrap();
        struct Fixture(std::path::PathBuf);
        impl Drop for Fixture {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let root = Fixture(root);
        let store = OfflineStore::open(&root.0).unwrap();
        let item = Item {
            id: "track".into(),
            name: "Fixture track".into(),
            kind: "track".into(),
            artists: "Fixture artist".into(),
            artist_credits: vec![],
            album_artist: None,
            album_id: String::new(),
            album_name: String::new(),
            duration_ms: 1000,
            has_audio: true,
            track_number: 1,
            disc_number: 1,
        };
        let _slot = crate::offline::DOWNLOAD_TEST.lock().await;
        let typed = Wire::new(vec![reply(
            404,
            &[("Content-Type", "application/json")],
            r#"{"error":{"code":"MEDIA_UNAVAILABLE","message":"The offline media request could not be completed."}}"#,
        )]);
        let api = typed.api();
        assert_eq!(
            store
                .download(&api, &api.test_session(), &item)
                .await
                .unwrap_err(),
            Error::Api(Api::response_error(404, false)),
        );
        assert_eq!(
            typed
                .recorded()
                .iter()
                .map(|r| r.first_line.as_str())
                .collect::<Vec<_>>(),
            ["GET /api/me/offline/v1/tracks/track/bundle HTTP/1.1",]
        );

        let legacy = Wire::new(vec![
            reply(404, &[("Content-Type", "text/plain")], "404 page not found"),
            reply(403, &[], "denied"),
        ]);
        let api = legacy.api();
        assert_eq!(
            store
                .download(&api, &api.test_session(), &item)
                .await
                .unwrap_err(),
            Error::Api(Api::response_error(403, false)),
        );
        assert_eq!(
            legacy
                .recorded()
                .iter()
                .map(|r| r.first_line.as_str())
                .collect::<Vec<_>>(),
            [
                "GET /api/me/offline/v1/tracks/track/bundle HTTP/1.1",
                "GET /api/me/offline/v1/tracks/track/media HTTP/1.1",
            ]
        );
    }

    #[tokio::test]
    async fn offline_media_busy_retries_identical_requests_before_opening_the_body() {
        let version = format!("sha256:{}", "0".repeat(64));
        let etag = format!("\"{version}\"");
        let busy = reply(429, &[("Retry-After", "1")], "private busy details");
        let wire = Wire::new(vec![
            busy.clone(),
            json(r#"{"version":1}"#),
            busy,
            reply(
                200,
                &[("Content-Type", "audio/flac"), ("ETag", &etag)],
                "beep",
            ),
        ]);
        let api = wire.api();
        let session = api.test_session();
        let started = Instant::now();
        assert_eq!(
            api.offline_manifest(&session, "track").await.unwrap(),
            br#"{"version":1}"#
        );
        let body = api
            .offline_audio(&session, "track", &version, "audio/flac", 4)
            .await
            .unwrap();
        assert_eq!(fixture_audio(body).await, b"beep");
        assert!(started.elapsed() >= Duration::from_secs(2));
        let requests = wire.recorded();
        assert_eq!(requests.len(), 4);
        for pair in requests.chunks_exact(2) {
            assert_eq!(pair[0].first_line, pair[1].first_line);
            assert_eq!(pair[0].header("cookie"), pair[1].header("cookie"));
            assert_eq!(pair[0].header("accept"), pair[1].header("accept"));
        }
    }

    #[tokio::test]
    async fn busy_retry_stops_on_a_mode_change_and_does_not_resume_after_reconnect() {
        let wire = Wire::new(vec![
            reply(429, &[("Retry-After", "2")], "busy"),
            json("{}"),
        ]);
        let api = wire.api();
        let mut session = api.test_session();
        let cooldown = crate::api_transport::Cooldown::default();
        session.observe_backpressure(cooldown.clone());
        let (result, ()) = tokio::time::timeout(Duration::from_secs(1), async {
            tokio::join!(api.offline_manifest(&session, "track"), async {
                // Wait for header admission, not merely for the server to see the request.
                while cooldown.remaining(tokio::time::Instant::now()).is_zero() {
                    tokio::task::yield_now().await;
                }
                session.set_offline(true);
                session.set_offline(false);
            })
        })
        .await
        .unwrap();
        assert_eq!(failure(result), OFFLINE);
        assert_eq!(wire.recorded().len(), 1);
        let now = tokio::time::Instant::now();
        assert!(cooldown.remaining(now) > Duration::from_secs(1));
        assert!(cooldown.remaining(now + Duration::from_secs(2)).is_zero());
    }

    #[tokio::test]
    async fn busy_does_not_replay_mutations_or_retry_an_excessive_server_delay() {
        let wire = Wire::new(vec![
            reply(429, &[("Retry-After", "0")], "private login details"),
            reply(429, &[("Retry-After", "0")], "private ticket details"),
            reply(429, &[("Retry-After", "60")], "private media details"),
        ]);
        let api = wire.api();
        let session = api.test_session();
        assert_eq!(
            failure(api.login("listener", "password").await).message,
            "Sign-in is temporarily unavailable."
        );
        assert_eq!(failure(api.account_upgrade(&session).await).status, 429);
        let mut transfer = session.clone();
        let wait = crate::api_transport::Cooldown::default();
        transfer.observe_backpressure(wait.clone());
        let before = tokio::time::Instant::now();
        let busy = failure(api.offline_manifest(&transfer, "track").await);
        assert_eq!(wait.remaining(before), Duration::from_secs(60));
        assert!(session.retry_after.is_none());
        assert_eq!(busy.status, 429);
        assert_eq!(busy.message, "The server is temporarily busy.");
        let requests = wire.recorded();
        assert_eq!(requests.len(), 3);
        assert!(
            requests[1]
                .first_line
                .starts_with("POST /api/me/player/connect ")
        );
        assert!(requests[2].first_line.starts_with("GET /api/me/offline/"));
    }

    #[tokio::test]
    async fn offline_audio_is_pinned_to_exact_origin_version_and_representation() {
        let version = format!("sha256:{}", "0".repeat(64));
        let etag = format!("\"{version}\"");
        let weak = format!("W/{etag}");
        let wire = Wire::new(vec![
            json(r#"{"version":1}"#),
            reply(
                200,
                &[("Content-Type", "audio/flac"), ("ETag", &etag)],
                "beep",
            ),
            reply(
                200,
                &[("Content-Type", "audio/flac"), ("ETag", &weak)],
                "beep",
            ),
            reply(
                200,
                &[
                    ("Content-Type", "audio/flac; charset=binary"),
                    ("ETag", &etag),
                ],
                "beep",
            ),
            reply(
                200,
                &[("Content-Type", "audio/flac"), ("ETag", &etag)],
                "beep!",
            ),
            reply(409, &[], "media changed"),
        ]);
        let api = wire.api();
        let session = api.test_session();
        let id = "track% ?#";
        assert_eq!(
            api.offline_manifest(&session, id).await.unwrap(),
            br#"{"version":1}"#
        );
        assert_eq!(
            fixture_audio(
                api.offline_audio(&session, id, &version, "audio/flac", 4)
                    .await
                    .unwrap()
            )
            .await,
            b"beep"
        );
        for _ in 0..3 {
            assert_eq!(
                failure(
                    api.offline_audio(&session, id, &version, "audio/flac", 4)
                        .await
                ),
                INVALID_RESPONSE
            );
        }
        let stale = failure(
            api.offline_audio(&session, id, &version, "audio/flac", 4)
                .await,
        );
        assert_eq!(stale.status, 409);
        assert!(matches!(
            crate::collections::pin_failure(stale),
            crate::collections::PinFailure::Conflict
        ));
        assert_eq!(
            failure(
                api.offline_audio(&session, id, "sha256:unbound", "audio/flac", 4)
                    .await
            ),
            INVALID_INPUT
        );
        assert_eq!(
            failure(
                api.offline_audio(&session, id, &version, "audio/flac", 0)
                    .await
            ),
            INVALID_INPUT
        );
        session.set_offline(true);
        assert_eq!(failure(api.offline_manifest(&session, id).await), OFFLINE);
        let requests = wire.recorded();
        assert_eq!(requests.len(), 6);
        assert_eq!(
            requests[0].first_line,
            "GET /api/me/offline/v1/tracks/track%25%20%3F%23/media HTTP/1.1"
        );
        assert_eq!(
            requests[1].first_line,
            format!(
                "GET /api/me/offline/v1/tracks/track%25%20%3F%23/audio?version=sha256%3A{} HTTP/1.1",
                "0".repeat(64)
            )
        );
        assert_eq!(requests[1].header("accept"), Some("audio/flac"));
        assert!(requests[1].header("range").is_none());
        assert!(requests.iter().all(|request| {
            request.header("cookie") == Some("spofify_session=synthetic")
                && request.header("origin") == Some(wire.origin.as_str())
        }));
    }

    #[tokio::test]
    async fn offline_collections_use_only_fixed_manifest_routes() {
        let wire = Wire::new(vec![json("{}"), json("{}"), json("{}")]);
        let api = wire.api();
        let session = api.test_session();
        for (kind, id, cursor) in [
            ("albums", "album %?", None),
            ("artists", "artist:1", Some("opaque&=cursor")),
            ("playlists", "pl1_demo", Some("of1_ok.test")),
        ] {
            assert_eq!(
                api.offline_collection_manifest(&session, kind, id, cursor)
                    .await
                    .unwrap(),
                b"{}"
            );
        }
        assert_eq!(
            failure(
                api.offline_collection_manifest(&session, "tracks", "t", None)
                    .await
            ),
            INVALID_INPUT
        );
        assert_eq!(
            failure(
                api.offline_collection_manifest(&session, "playlists", "not/a/playlist", None)
                    .await
            ),
            INVALID_INPUT
        );
        assert_eq!(
            failure(
                api.offline_collection_manifest(&session, "artists", "ar", Some("\n"))
                    .await
            ),
            INVALID_INPUT
        );
        let requests = wire.recorded();
        assert_eq!(requests.len(), 3);
        assert_eq!(
            requests[0].first_line,
            "GET /api/me/offline/v1/albums/album%20%25%3F/manifest?limit=20 HTTP/1.1"
        );
        assert_eq!(
            requests[1].first_line,
            "GET /api/me/offline/v1/artists/artist:1/manifest?limit=20&cursor=opaque%26%3Dcursor HTTP/1.1"
        );
        assert_eq!(
            requests[2].first_line,
            "GET /api/me/offline/v1/playlists/pl1_demo/manifest?limit=20&cursor=of1_ok.test HTTP/1.1"
        );
    }

    const SOCKET_TICKET: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    fn socket_reply(request: &Recorded, extra: &str) -> Vec<u8> {
        use tokio_tungstenite::tungstenite::handshake::derive_accept_key;
        let key = request.header("sec-websocket-key").unwrap();
        let accept = derive_accept_key(key.as_bytes());
        format!(
            "HTTP/1.1 101 Switching Protocols\r\nConnection: keep-alive, Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Accept: {accept}\r\n{extra}\r\n"
        ).into_bytes()
    }

    #[tokio::test]
    async fn account_upgrade_uses_csrf_ticket_and_exact_credentialed_handshake() {
        let wire = Wire::with_responder(
            vec![
                json(&format!(r#"{{"ticket":"{SOCKET_TICKET}"}}"#)),
                Vec::new(),
            ],
            |request, response| {
                if response.is_empty() {
                    socket_reply(request, "")
                } else {
                    response
                }
            },
        );
        let api = wire.api();
        let session = api.test_session();
        let upgrade = api.account_upgrade(&session).await.unwrap();
        assert_eq!(upgrade.ticket, SOCKET_TICKET);
        let requests = wire.recorded();
        let [ticket, socket] = requests.as_slice() else {
            panic!("expected exactly two requests")
        };
        assert_eq!(ticket.first_line, "POST /api/me/player/connect HTTP/1.1");
        assert_eq!(ticket.body, b"{}");
        assert_eq!(ticket.header("x-csrf-token"), Some("synthetic"));
        assert_eq!(ticket.header("content-type"), Some("application/json"));
        assert_eq!(socket.first_line, "GET /api/me/player/socket HTTP/1.1");
        assert_eq!(socket.header("connection"), Some("Upgrade"));
        assert_eq!(socket.header("upgrade"), Some("websocket"));
        assert!(socket.header("sec-websocket-protocol").is_none());
        assert_eq!(socket.header("sec-websocket-version"), Some("13"));
        assert_eq!(socket.header("spofify-playback-start"), Some("1"));
        assert!(ticket.header("spofify-playback-start").is_none());
        assert!(socket.body.is_empty());
        assert!(socket.header("x-csrf-token").is_none());
        assert!(
            socket
                .headers
                .iter()
                .all(|(_, value)| !value.contains(SOCKET_TICKET))
        );
        for request in [ticket, socket] {
            assert_eq!(request.header("cookie"), Some("spofify_session=synthetic"));
            assert_eq!(request.header("origin"), Some(wire.origin.as_str()));
        }
    }

    #[test]
    fn account_upgrade_checks_headerless_rfc_handshake() {
        let response = hyper::Response::builder()
            .version(hyper::Version::HTTP_11)
            .status(101)
            .header("Connection", "keep-alive, UpGrAdE")
            .header("Upgrade", "WebSocket")
            .header("Sec-WebSocket-Accept", "expected")
            .body("")
            .unwrap();
        let check = |response: hyper::Response<&'static str>| {
            validate_websocket_upgrade(&response.into(), "expected")
        };
        assert_eq!(check(response.clone()), Ok(()));

        let mut http10 = response.clone();
        *http10.version_mut() = hyper::Version::HTTP_10;
        assert_eq!(check(http10), Err(INVALID_RESPONSE));
        for name in [
            header::CONNECTION,
            header::UPGRADE,
            header::SEC_WEBSOCKET_ACCEPT,
        ] {
            let mut missing = response.clone();
            missing.headers_mut().remove(&name);
            assert_eq!(check(missing), Err(INVALID_RESPONSE), "missing {name}");
        }
        for (name, value) in [
            (header::SEC_WEBSOCKET_PROTOCOL, "unsolicited"),
            (header::SEC_WEBSOCKET_EXTENSIONS, "permessage-deflate"),
            (header::SEC_WEBSOCKET_ACCEPT, "expected"),
            (header::CONTENT_LENGTH, "0"),
            (header::TRANSFER_ENCODING, "chunked"),
        ] {
            let mut extra = response.clone();
            extra
                .headers_mut()
                .append(&name, HeaderValue::from_static(value));
            assert_eq!(check(extra), Err(INVALID_RESPONSE), "extra {name}");
        }
        let mut wrong_accept = response;
        wrong_accept.headers_mut().insert(
            header::SEC_WEBSOCKET_ACCEPT,
            HeaderValue::from_static("wrong"),
        );
        assert_eq!(check(wrong_accept), Err(INVALID_RESPONSE));
    }

    #[tokio::test]
    async fn account_upgrade_rejects_bad_ticket_and_bad_handshake_and_revokes_on_401() {
        let wire = Wire::new(vec![json(r#"{"ticket":"short"}"#)]);
        let api = wire.api();
        let session = api.test_session();
        assert_eq!(
            failure(api.account_upgrade(&session).await),
            INVALID_RESPONSE
        );
        assert_eq!(wire.recorded().len(), 1);

        let ticket = json(&format!(r#"{{"ticket":"{SOCKET_TICKET}"}}"#));
        let wire = Wire::with_responder(vec![ticket.clone(), Vec::new()], |request, response| {
            if response.is_empty() {
                socket_reply(request, "Sec-WebSocket-Protocol: unsolicited\r\n")
            } else {
                response
            }
        });
        let api = wire.api();
        let session = api.test_session();
        assert_eq!(
            failure(api.account_upgrade(&session).await),
            INVALID_RESPONSE
        );
        let requests = wire.recorded();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].header("x-spofify-device-kind"), None);
        assert_eq!(requests[1].header("x-spofify-device-kind"), Some("desktop"));

        let wire = Wire::new(vec![ticket, reply(401, &[], "synthetic error")]);
        let api = wire.api();
        let session = api.test_session();
        assert_eq!(failure(api.account_upgrade(&session).await), EXPIRED);
        assert!(session.is_expired());
        assert_eq!(failure(api.account_upgrade(&session).await), EXPIRED);
        assert_eq!(wire.recorded().len(), 2);
    }

    #[test]
    fn explicit_http_and_https_accept_canonical_origins() {
        assert_eq!(
            Origin::parse(" HTTPS://Example.COM:443/ ")
                .unwrap()
                .as_str(),
            "https://example.com"
        );
        assert_eq!(
            Origin::parse("http://127.0.0.1:80/").unwrap().as_str(),
            "http://127.0.0.1"
        );
        for host in [
            "127.0.0.1",
            "127.255.255.254",
            "10.0.0.0",
            "172.16.0.0",
            "172.31.255.255",
            "192.168.1.2",
            "100.64.0.0",
            "100.127.255.255",
            "[::1]",
            "[fc00::]",
            "[fd7a:115c:a1e0::1]",
            "localhost",
            "music.local",
            "example.com",
            "203.0.113.7",
            "[2001:db8::1]",
        ] {
            assert!(Origin::parse(&format!("http://{host}")).is_ok(), "{host}");
        }
        for host in [
            "0.0.0.0",
            "127.1",
            "2130706433",
            "0x7f000001",
            "0177.0.0.1",
            "[::]",
            "[fc00::1%25eth0]",
        ] {
            assert!(Origin::parse(&format!("http://{host}")).is_err(), "{host}");
        }
        for origin in [
            "https://u:p@example.com",
            "https://@example.com",
            "https://example.com/a",
            "https://example.com/..",
            "https://example.com//",
            "https://example.com/%2f",
            "https://example.com?",
            "https://example.com/#",
            "https://example.com\\x",
            "https://exa\nmple.com",
            "https://example.com:",
            "https://example.com:99999",
            "https://example.com:0",
            "ftp://example.com",
            "example.com",
        ] {
            assert!(Origin::parse(origin).is_err(), "{origin}");
        }
    }

    #[test]
    fn cookie_policy_rejects_missing_unsafe_duplicate_or_expired_attributes() {
        let origin = Origin::parse("http://127.0.0.1:1234").unwrap();
        let check = |cookie: &str| {
            let mut headers = header::HeaderMap::new();
            headers.insert(header::SET_COOKIE, HeaderValue::from_str(cookie).unwrap());
            session_cookie(&origin, &headers).is_ok()
        };
        assert!(check(VALID_COOKIE));
        assert!(check(
            "spofify_session=x; Path=/; HttpOnly; Expires=Wed, 01 Jan 2031 00:00:00 GMT"
        ));
        for cookie in [
            "spofify_session=x; Path=/; HttpOnly",
            "spofify_session=x; Path=/; Max-Age=3600",
            "spofify_session=x; HttpOnly; Max-Age=3600",
            "spofify_session=x; Path=/api; HttpOnly; Max-Age=3600",
            "spofify_session=x; Path=/; HttpOnly; Max-Age=3600; Secure",
            "spofify_session=x; Path=/; HttpOnly; Max-Age=3600; Domain=127.0.0.1",
            "spofify_session=x; Path=/; HttpOnly; Max-Age=3600; Domain=",
            "spofify_session=x; Path=/; Path=/; HttpOnly; Max-Age=3600",
            "spofify_session=x; Path=/; HttpOnly=false; Max-Age=3600",
            "spofify_session=x; Path=/; HttpOnly; Max-Age=0",
            "spofify_session=x; Path=/; HttpOnly; Max-Age=-1",
            "spofify_session=x; Path=/; HttpOnly; Max-Age=bad",
            "spofify_session=x; Path=/; HttpOnly; Expires=Thu, 01 Jan 1970 00:00:01 GMT",
            "spofify_session=x; Path=/; HttpOnly; Expires=invalid",
            "spofify_session=; Path=/; HttpOnly; Max-Age=3600",
            "__Host-spofify_session=x; Path=/; HttpOnly; Max-Age=3600",
        ] {
            assert!(!check(cookie), "accepted unsafe cookie fixture");
        }
        let secure = Origin::parse("https://example.com").unwrap();
        let mut headers = header::HeaderMap::new();
        headers.insert(
            header::SET_COOKIE,
            HeaderValue::from_static(
                "__Host-spofify_session=x; Path=/; HttpOnly; Secure; Max-Age=3600",
            ),
        );
        assert!(session_cookie(&secure, &headers).is_ok());
        headers.append(
            header::SET_COOKIE,
            headers.get(header::SET_COOKIE).unwrap().clone(),
        );
        assert!(session_cookie(&secure, &headers).is_err());
        headers.clear();
        headers.insert(header::SET_COOKIE, HeaderValue::from_static(VALID_COOKIE));
        assert!(session_cookie(&secure, &headers).is_err());
    }

    #[tokio::test]
    async fn login_browse_and_logout_match_wire_contract_without_leaking_private_paths() {
        let wire = Wire::new(vec![login_reply(), json(ALBUM_TRACKS), reply(204, &[], "")]);
        let api = wire.api();
        let session = api.login("listener", "synthetic-password").await.unwrap();
        assert_eq!(session.username, "listener");
        let page = browse(&api, &session).await.unwrap();
        assert_eq!(page.limit, 20);
        assert_eq!(page.items.len(), 1);
        let track = &page.items[0];
        assert_eq!(track.album_id, ALBUM_ID);
        assert_eq!(track.artists[0].name, "Artist One");
        assert_eq!(track.artists[1].name, "Guest Artist");
        assert!(track.artists[1].id.is_empty());
        assert!(track.has_audio);
        assert_eq!(track.duration_ms, 123000);
        assert!(!format!("{page:?}").contains("/private/"));
        let clone = session.clone();
        api.logout(&session).await.unwrap();
        assert!(failure(browse(&api, &clone).await).expired);
        let requests = wire.recorded();
        assert_eq!(requests.len(), 3);
        let login = &requests[0];
        assert_eq!(login.first_line, "POST /api/auth/login HTTP/1.1");
        assert_eq!(login.header("origin"), Some(wire.origin.as_str()));
        assert_eq!(login.header("x-spofify-login"), Some("1"));
        assert_eq!(login.header("x-spofify-session-mode"), None);
        assert_eq!(login.header("cookie"), None);
        assert_eq!(login.header("x-csrf-token"), None);
        let body: serde_json::Value = serde_json::from_slice(&login.body).unwrap();
        assert_eq!(
            body,
            serde_json::json!({"username":"listener","password":"synthetic-password"})
        );
        let browse = &requests[1];
        let target = browse.first_line.split_whitespace().nth(1).unwrap();
        let url = Url::parse(&format!("{}{target}", wire.origin.as_str())).unwrap();
        assert_eq!(url.path(), "/api/library");
        let query: std::collections::BTreeMap<_, _> = url.query_pairs().into_owned().collect();
        assert_eq!(
            query,
            [
                ("kind", "tracks"),
                ("scope", "all"),
                ("availability", "in-library"),
                ("albumId", ALBUM_ID),
                ("limit", "20"),
                ("offset", "0")
            ]
            .into_iter()
            .map(|(k, v)| (k.to_owned(), v.to_owned()))
            .collect()
        );
        assert_eq!(
            browse.header("cookie"),
            Some("spofify_session=cookie-secret")
        );
        assert_eq!(browse.header("x-csrf-token"), None);
        let logout = &requests[2];
        assert_eq!(logout.first_line, "POST /api/auth/logout HTTP/1.1");
        assert_eq!(logout.header("x-csrf-token"), Some("csrf-secret"));
        assert_eq!(logout.header("cookie"), browse.header("cookie"));
        assert_eq!(logout.header("origin"), Some(wire.origin.as_str()));
        assert_eq!(logout.body, b"{}");
    }

    #[tokio::test]
    async fn empty_or_invalid_search_and_cross_client_session_never_contact_server() {
        let wire = Wire::new(vec![]);
        let api = wire.api();
        let session = api.test_session();
        for query in ["", "   "] {
            assert!(
                api.unified_search(&session, query, None, PAGE_SIZE)
                    .await
                    .unwrap()
                    .items
                    .is_empty()
            );
        }
        for query in ["a\nb".to_owned(), "x".repeat(201), "é".repeat(201)] {
            assert_eq!(
                failure(api.unified_search(&session, &query, None, PAGE_SIZE).await),
                INVALID_INPUT
            );
        }
        assert!(browse(&wire.api(), &session).await.is_err());
        assert!(api.login("listener", &"x".repeat(2049)).await.is_err());
        assert!(wire.recorded().is_empty());
    }

    #[tokio::test]
    async fn unauthorized_revokes_clones_but_failed_login_is_not_session_expiry() {
        let malicious = r#"{"error":"csrf-secret cookie-secret /private/path password"}"#;
        let wire = Wire::new(vec![
            reply(401, &[], malicious),
            login_reply(),
            reply(401, &[], malicious),
        ]);
        let api = wire.api();
        let error = failure(api.login("listener", "password").await);
        assert!(!error.expired);
        assert_eq!(error.message, "Invalid username or password.");
        let session = api.login("listener", "password").await.unwrap();
        let clone = session.clone();
        assert!(failure(browse(&api, &session).await).expired);
        let error = failure(browse(&api, &clone).await);
        assert!(error.expired);
        assert!(!format!("{error:?} {error}").contains("secret"));
        assert_eq!(wire.recorded().len(), 3);
    }

    #[tokio::test]
    async fn failed_or_cancelled_logout_cannot_leave_a_usable_clone() {
        let wire = Wire::new(vec![
            login_reply(),
            reply(503, &[("Retry-After", "0")], "secret"),
        ]);
        let api = wire.api();
        let session = api.login("listener", "password").await.unwrap();
        let clone = session.clone();
        assert!(api.logout(&session).await.is_err());
        assert!(failure(browse(&api, &clone).await).expired);
        assert_eq!(wire.recorded().len(), 2);

        let wire = Wire::new(vec![login_reply(), Vec::new()]);
        let api = wire.api();
        let session = api.login("listener", "password").await.unwrap();
        let logout = api.logout(&session);
        tokio::pin!(logout);
        // Poll once into the request await, then drop the cancellation future.
        tokio::select! {
            _ = &mut logout => {},
            _ = tokio::time::sleep(Duration::from_millis(1)) => {},
        }
        assert!(failure(browse(&api, &session).await).expired);
    }

    #[tokio::test]
    async fn redirects_never_forward_cookie_or_credentials_and_statuses_never_retry() {
        let destination = Wire::new(vec![]);
        let location = format!("{}/stolen", destination.origin.as_str());
        let wire = Wire::new(vec![
            login_reply(),
            reply(302, &[("Location", &location)], ""),
            reply(503, &[("Retry-After", "0")], "secret"),
            Vec::new(),
        ]);
        let api = wire.api();
        let session = api.login("listener", "password").await.unwrap();
        assert!(!failure(browse(&api, &session).await).expired);
        assert_eq!(destination.recorded().len(), 0);
        assert!(api.login("listener", "password").await.is_err());
        assert_eq!(wire.recorded().len(), 3);
        assert!(api.login("listener", "password").await.is_err());
        assert_eq!(wire.recorded().len(), 4);
    }

    #[tokio::test]
    async fn malformed_or_oversized_json_pages_are_rejected() {
        let mut bad = vec![
            json("not JSON secret"),
            reply(200, &[("Content-Type", "text/html")], ALBUM_TRACKS),
            json(&ALBUM_TRACKS.replace("\"limit\":20", "\"limit\":100")),
            json(&ALBUM_TRACKS.replace("\"offset\":0", "\"offset\":1")),
            json(&ALBUM_TRACKS.replace("\"total\":1", "\"total\":0")),
            json(&ALBUM_TRACKS.replace("\"kind\":\"track\"", "\"kind\":\"album\"")),
            json(&ALBUM_TRACKS.replace("\"durationMs\":123000", "\"durationMs\":-1")),
            json(&ALBUM_TRACKS.replace("First track", &"x".repeat(1025))),
            json(&" ".repeat(catalog::CATALOG_BODY + 1)),
            json(r#"{"items":null,"total":0,"offset":0,"limit":20}"#),
        ];
        let count = bad.len();
        bad.insert(0, login_reply());
        let wire = Wire::new(bad);
        let api = wire.api();
        let session = api.login("listener", "password").await.unwrap();
        for _ in 0..count {
            assert_eq!(failure(browse(&api, &session).await), INVALID_RESPONSE);
        }
        assert_eq!(wire.recorded().len(), count + 1);
    }

    #[tokio::test]
    async fn login_requires_valid_summary_and_exactly_one_valid_cookie() {
        let responses = vec![
            json(SUMMARY),
            reply(
                200,
                &[
                    ("Content-Type", "application/json"),
                    ("Set-Cookie", VALID_COOKIE),
                    ("Set-Cookie", VALID_COOKIE),
                ],
                SUMMARY,
            ),
            reply(
                200,
                &[
                    ("Content-Type", "application/json"),
                    ("Set-Cookie", VALID_COOKIE),
                ],
                &SUMMARY.replace("\"user\"", "\"root\""),
            ),
            reply(
                200,
                &[
                    ("Content-Type", "application/json"),
                    ("Set-Cookie", VALID_COOKIE),
                ],
                &SUMMARY.replace("csrf-secret", ""),
            ),
            reply(
                200,
                &[
                    ("Content-Type", "application/json"),
                    ("Set-Cookie", VALID_COOKIE),
                ],
                &SUMMARY.replace("csrf-secret", "csrf\\r\\nInjected"),
            ),
        ];
        let count = responses.len();
        let wire = Wire::new(responses);
        let api = wire.api();
        for _ in 0..count {
            assert_eq!(
                failure(api.login("listener", "password").await),
                INVALID_RESPONSE
            );
        }
        assert_eq!(wire.recorded().len(), count);
    }

    #[tokio::test]
    async fn account_ticket_failures_are_bounded_redacted_and_never_retried() {
        let ticket = format!(r#"{{"ticket":"{SOCKET_TICKET}"}}"#);
        let wire = Wire::new(vec![
            json(&format!("{ticket}{}", " ".repeat(TICKET_BODY))),
            json(&format!(
                r#"{{"ticket":"{SOCKET_TICKET}","ticket":"{SOCKET_TICKET}"}}"#
            )),
            reply(409, &[], "private diagnostic and synthetic secret"),
            reply(401, &[], "private diagnostic"),
        ]);
        let api = wire.api();
        let session = api.test_session();
        for index in 0..2 {
            assert_eq!(
                failure(api.account_upgrade(&session).await),
                INVALID_RESPONSE
            );
            assert_eq!(wire.recorded().len(), index + 1);
        }
        let err = failure(api.account_upgrade(&session).await);
        assert_eq!(err.status, 409);
        assert!(!err.expired);
        assert!(!format!("{err:?}").contains("secret"));
        assert_eq!(wire.recorded().len(), 3);
        assert_eq!(failure(api.account_upgrade(&session).await), EXPIRED);
        assert_eq!(failure(api.account_upgrade(&session).await), EXPIRED);
        assert_eq!(wire.recorded().len(), 4);
    }

    #[tokio::test]
    async fn streaming_audio_preflight_checks_owner_and_lifetime_before_mode_or_route() {
        let origin = Origin::parse("https://fixture.invalid").unwrap();
        let api = Api::new(origin.clone()).unwrap();
        let foreign = Api::new(origin).unwrap().test_session();
        let expired = api.test_session_with_deadline(Instant::now());
        let rolling = api.test_session_with_deadline(Instant::now());
        rolling.lifetime().deadline.server_expires = Some(OffsetDateTime::now_utc());
        let revoked = api.test_session();
        revoked.lifetime().revocation = Some(EXPIRED);
        let live = api.test_session();
        let version = format!("sha256:{}", "0".repeat(64));
        for (session, expected) in [
            (&foreign, api.check_session_owner(&foreign).unwrap_err()),
            (&expired, EXPIRED),
            (&rolling, ROLLING_DEADLINE),
            (&revoked, EXPIRED),
            (&live, OFFLINE),
        ] {
            session.set_offline(true);
            for id in ["track", ""] {
                assert_eq!(api.media(session, id).await.err(), Some(expected));
                assert_eq!(
                    api.offline_audio(session, id, &version, "audio/wav", 4)
                        .await
                        .err(),
                    Some(expected)
                );
            }
        }
    }

    #[tokio::test]
    async fn streaming_body_fences_mode_roundtrips_and_lifetime_before_exposing_bytes() {
        let api = Api::new(Origin::parse("https://fixture.invalid").unwrap()).unwrap();
        for revoke in [false, true] {
            let session = api.test_session();
            let pending =
                futures_util::stream::once(async { Ok(hyper::body::Bytes::from_static(b"data")) });
            let mut body = AudioBody::test_stream(&session, 4, pending);
            session.set_offline(true);
            session.set_offline(false);
            if revoke {
                session.lifetime().revocation = Some(EXPIRED);
            }
            assert_eq!(
                body.chunk().await.err(),
                Some(if revoke { EXPIRED } else { OFFLINE })
            );
        }
    }

    #[tokio::test]
    async fn media_is_encoded_once_authenticated_and_rejects_partial_or_short_response() {
        let declared = 36 * 1024 * 1024;
        let short = format!("HTTP/1.1 200 Test\r\nContent-Length: {declared}\r\nContent-Type: audio/flac\r\nConnection: close\r\n\r\n").into_bytes();
        let wire = Wire::new(vec![
            login_reply(),
            reply(200, &[("Content-Type", "audio/flac")], "synthetic-audio"),
            reply(
                200,
                &[("Content-Type", "application/octet-stream")],
                "synthetic-audio",
            ),
            reply(200, &[("Content-Type", "text/html")], "secret"),
            short,
            reply(
                206,
                &[
                    ("Content-Type", "audio/flac"),
                    ("Content-Range", "bytes 0-1/4"),
                ],
                "ab",
            ),
            reply(200, &[("Content-Type", "audio/flac")], ""),
            reply(401, &[], "secret"),
        ]);
        let api = wire.api();
        let session = api.login("listener", "password").await.unwrap();
        assert_eq!(
            fixture_audio(api.media(&session, "a/b%2Fc ?#").await.unwrap()).await,
            b"synthetic-audio"
        );
        assert_eq!(
            fixture_audio(api.media(&session, "track").await.unwrap()).await,
            b"synthetic-audio"
        );
        assert!(api.media(&session, "track").await.is_err()); // MIME
        let mut body = api.media(&session, "track").await.unwrap();
        assert_eq!(body.len(), declared);
        assert!(body.chunk().await.is_err()); // short HTTP body
        for _ in 0..2 {
            assert!(api.media(&session, "track").await.is_err());
        }
        assert!(failure(api.media(&session, "track").await).expired);
        assert!(failure(api.media(&session, "track").await).expired);
        let requests = wire.recorded();
        assert_eq!(requests.len(), 8);
        assert_eq!(
            requests[1].first_line,
            "GET /api/library/tracks/a%2Fb%252Fc%20%3F%23/audio HTTP/1.1"
        );
        assert_eq!(
            requests[1].header("cookie"),
            Some("spofify_session=cookie-secret")
        );
        assert_eq!(requests[1].header("x-csrf-token"), None);
        assert_eq!(requests[1].header("origin"), Some(wire.origin.as_str()));
    }

    #[tokio::test]
    async fn chunked_json_bound_and_request_deadline_are_enforced() {
        // Valid JSON padded past the bound; a JSON parse error alone must not satisfy the test.
        let body = format!("{ALBUM_TRACKS}{}", " ".repeat(catalog::CATALOG_BODY));
        let chunked = format!("HTTP/1.1 200 Test\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n{:x}\r\n{}\r\n0\r\n\r\n", body.len(), body).into_bytes();
        let wire = Wire::new(vec![login_reply(), chunked, b"STALL".to_vec()]);
        let mut api = wire.api();
        let session = api.login("listener", "password").await.unwrap();
        assert_eq!(failure(browse(&api, &session).await), INVALID_RESPONSE);
        // Shorten the production deadline for this test, but leave time for
        // the request to reach the peer before its deliberately delayed reply.
        api.client = Some(
            Client::builder()
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .retry(reqwest::retry::never())
                .timeout(Duration::from_millis(300))
                .build()
                .unwrap(),
        );
        assert_eq!(failure(browse(&api, &session).await), NETWORK);
        assert_eq!(wire.recorded().len(), 3);
    }

    #[tokio::test]
    async fn expired_cookie_is_not_sent_and_unsolicited_browse_cookie_is_ignored() {
        let wire = Wire::new(vec![
            login_reply(),
            reply(
                200,
                &[
                    ("Content-Type", "application/json"),
                    (
                        "Set-Cookie",
                        "spofify_session=forged; Path=/; HttpOnly; Max-Age=3600",
                    ),
                ],
                ALBUM_TRACKS,
            ),
            json(ALBUM_TRACKS),
        ]);
        let api = wire.api();
        let session = api.login("listener", "password").await.unwrap();
        browse(&api, &session).await.unwrap();
        browse(&api, &session).await.unwrap();
        assert_eq!(
            wire.recorded()[2].header("cookie"),
            Some("spofify_session=cookie-secret")
        );
        session.lifetime().deadline.instant = Instant::now() - Duration::from_secs(1);
        assert!(failure(browse(&api, &session).await).expired);
        assert_eq!(wire.recorded().len(), 3);
    }
}
