//! Qobuz API client implementation

use reqwest::{Client, StatusCode};
use serde_json::Value;
use std::sync::Arc;
use tokio::sync::RwLock;

use super::auth::{
    get_timestamp, sign_file_url, sign_get_file_url, sign_request, sign_session_start,
};
use super::bundle::{self, BundleTokens};
use super::endpoints::{self, paths};
use super::error::{ApiError, Result};
use super::forbidden_breaker::ForbiddenBreaker;
use super::stream_report::{self, GrantLog, StreamGrant, StreamingEnd, StreamingStart};
use qbz_models::*;

const USER_AGENT: &str = "Mozilla/5.0 (X11; Linux x86_64; rv:120.0) Gecko/20100101 Firefox/120.0";

/// Read a short, log-safe preview of a response body — for diagnosing an
/// unexpected non-2xx (e.g. distinguishing an edge/WAF HTML 403 from the API's
/// JSON error envelope, issue #637). Bounded so a large/HTML body can't bloat
/// the log; prefixed with " : " so it reads well appended to an error message.
async fn body_preview(response: reqwest::Response) -> String {
    match response.text().await {
        Ok(body) => {
            let trimmed = body.trim();
            if trimmed.is_empty() {
                " : <empty body>".to_string()
            } else {
                let preview: String = trimmed.chars().take(200).collect();
                format!(" : {preview}")
            }
        }
        Err(_) => String::new(),
    }
}

/// CMAF session state (session/start + infos for key derivation)
struct CmafSession {
    session_id: String,
    infos: String,
    expires_at: u64,
}

/// The seeds `QobuzClient::cmaf_seed` probes, in order: the bundle's extracted
/// candidates, then any decoded app secret not already among them.
///
/// The secrets are there because the seed IS one of them (see
/// `bundle::extract_cmaf_seed_candidates`), and because a bundle cache written
/// before that was understood holds no candidates at all — every 2.5.0
/// install's. Without them such a cache stays seedless, and CMAF off, until
/// Qobuz happens to ship a new bundle.
fn cmaf_seed_candidates(tokens: &BundleTokens) -> Vec<String> {
    let mut candidates = tokens.cmaf_seeds.clone();
    for secret in &tokens.secrets {
        if !candidates.contains(secret) {
            candidates.push(secret.clone());
        }
    }
    candidates
}

/// Qobuz API client
pub struct QobuzClient {
    http: Client,
    tokens: Arc<RwLock<Option<BundleTokens>>>,
    session: Arc<RwLock<Option<UserSession>>>,
    /// Bearer credential for account-less operation (a Qobuz Connect pairing
    /// handoff's `jwt_api`). Used ONLY when no user session exists: everywhere
    /// a request would carry `X-User-Auth-Token`, it carries
    /// `Authorization: Bearer <jwt>` instead.
    bearer_api_jwt: Arc<RwLock<Option<String>>>,
    validated_secret: Arc<RwLock<Option<String>>>,
    /// The bundle CMAF seed candidate that actually signed a `session/start`,
    /// once one has. `None` means "not settled yet"; a settled FAILURE is
    /// `Some(None)` on the inner option of `cmaf_seed_probe_done` rather than
    /// here, so a bundle with no usable seed is probed once per process and not
    /// once per track.
    validated_cmaf_seed: Arc<RwLock<Option<String>>>,
    /// Set once the candidate list has been walked, whatever the outcome.
    /// Without it, a bundle with no working seed re-probes
    /// `MAX_CMAF_SEED_CANDIDATES` times on EVERY track load — the legacy
    /// fallback would still play, silently, at the cost of a burst of doomed
    /// requests per track.
    cmaf_seed_probe_done: Arc<RwLock<bool>>,
    locale: Arc<RwLock<String>>,
    cmaf_session: Arc<RwLock<Option<CmafSession>>>,
    /// Backs off the hot streaming paths after repeated 403s so a
    /// post-outage account hiccup can't be escalated into a per-IP edge block
    /// by the no-backoff prefetch scheduler (issue #637).
    forbidden_breaker: Arc<ForbiddenBreaker>,
    /// Format and blob of every stream URL this process was handed, for the
    /// play reports (issue #21). See [`crate::stream_report`].
    stream_grants: Arc<std::sync::Mutex<GrantLog>>,
}

impl Clone for QobuzClient {
    fn clone(&self) -> Self {
        Self {
            http: self.http.clone(),
            tokens: Arc::clone(&self.tokens),
            session: Arc::clone(&self.session),
            bearer_api_jwt: Arc::clone(&self.bearer_api_jwt),
            validated_secret: Arc::clone(&self.validated_secret),
            validated_cmaf_seed: Arc::clone(&self.validated_cmaf_seed),
            cmaf_seed_probe_done: Arc::clone(&self.cmaf_seed_probe_done),
            locale: Arc::clone(&self.locale),
            cmaf_session: Arc::clone(&self.cmaf_session),
            forbidden_breaker: Arc::clone(&self.forbidden_breaker),
            stream_grants: Arc::clone(&self.stream_grants),
        }
    }
}

impl QobuzClient {
    /// Create a new client
    pub fn new() -> Result<Self> {
        let http = Client::builder()
            .user_agent(USER_AGENT)
            .cookie_store(true)
            // Bound the TCP connect phase so a dead route (e.g. a stale CDN
            // address) can't hang startup. Does not affect body-read time, so
            // long streaming reads are unaffected.
            .connect_timeout(std::time::Duration::from_secs(10))
            // The stream-URL resolve of a skip runs under the same saturated link
            // as the CDN fetches; see `crate::dns`.
            .dns_resolver(crate::dns::shared())
            .build()?;

        Ok(Self {
            http,
            tokens: Arc::new(RwLock::new(None)),
            session: Arc::new(RwLock::new(None)),
            bearer_api_jwt: Arc::new(RwLock::new(None)),
            validated_secret: Arc::new(RwLock::new(None)),
            validated_cmaf_seed: Arc::new(RwLock::new(None)),
            cmaf_seed_probe_done: Arc::new(RwLock::new(false)),
            locale: Arc::new(RwLock::new("en".to_string())),
            cmaf_session: Arc::new(RwLock::new(None)),
            forbidden_breaker: Arc::new(ForbiddenBreaker::new()),
            stream_grants: Arc::new(std::sync::Mutex::new(GrantLog::default())),
        })
    }

    // === 403 circuit breaker (issue #637) ===

    /// Short-circuit an authenticated request when the 403 breaker is open.
    /// Returns `Err(ForbiddenCircuitOpen)` — no network is touched — so a
    /// post-outage 403 storm cannot get the user's IP edge-blocked. Callers put
    /// this at the top of the hot streaming paths.
    fn forbidden_guard(&self) -> Result<()> {
        // Test hook: `QBZ_FORCE_403=1` forces the breaker open so the whole 403
        // back-off path (no-network short-circuit + abort-fallback) can be
        // smoke-tested on a HEALTHY account, which otherwise can't reproduce
        // the incident. Off by default; issue #637.
        if std::env::var_os("QBZ_FORCE_403").is_some() {
            return Err(ApiError::ForbiddenCircuitOpen(30));
        }
        if let Some(remaining) = self.forbidden_breaker.blocked_for() {
            return Err(ApiError::ForbiddenCircuitOpen(remaining.as_secs()));
        }
        Ok(())
    }

    /// Feed an authenticated response's status to the breaker: a 403 counts
    /// toward opening it; any success resets it. Other statuses are neutral
    /// (they have their own handling and must not open the breaker).
    fn note_forbidden_status(&self, status: StatusCode) {
        if status == StatusCode::FORBIDDEN {
            if let Some(cooldown) = self.forbidden_breaker.record_forbidden() {
                log::warn!(
                    "[403-breaker] Repeated 403s from Qobuz — backing off for {}s (no network) \
                     to avoid an edge/IP block. See issue #637.",
                    cooldown.as_secs()
                );
            }
        } else if status.is_success() {
            self.forbidden_breaker.record_success();
        }
    }

    /// Initialize client by extracting bundle tokens.
    ///
    /// Warm start: if cached tokens exist, use them immediately so startup never
    /// blocks on Qobuz's (sometimes very slow) ~7 MB bundle download, then
    /// refresh in the background — re-downloading only if Qobuz rotated the
    /// bundle version. Cold start (first run or after a cache wipe): fetch now,
    /// bounded by a per-request timeout + a small retry so a slow/dead CDN can't
    /// hang forever.
    ///
    /// Returns `true` if it served cached tokens (warm), `false` if it had to do
    /// a live extraction (cold).
    pub async fn init(&self) -> Result<bool> {
        if let Some(cached) = bundle::load_cached_bundle() {
            let version = cached.bundle_version.clone();
            log::info!("[Bundle] Using cached tokens (version {})", version);
            *self.tokens.write().await = Some(cached.into());

            match self.http() {
                Ok(client) => {
                    let client = client.clone();
                    let tokens_arc = Arc::clone(&self.tokens);
                    tokio::spawn(async move {
                        if let Some(fresh) =
                            bundle::refresh_bundle_if_changed(&client, &version).await
                        {
                            *tokens_arc.write().await = Some(fresh);
                            log::info!("[Bundle] Background refresh applied rotated tokens");
                        }
                    });
                }
                Err(_) => {
                    log::info!("[Bundle] Offline mode - skipping background bundle refresh");
                }
            }
            return Ok(true);
        }

        log::info!("[Bundle] No cached tokens, extracting from Qobuz...");
        // Cold start: nothing cached, so the bundle has to be fetched now.
        let tokens = bundle::extract_and_cache_bundle_tokens(self.http()?).await?;
        *self.tokens.write().await = Some(tokens);
        Ok(false)
    }

    /// Get the current locale (internal use)
    async fn locale(&self) -> String {
        self.locale.read().await.clone()
    }

    /// Get app ID
    pub async fn app_id(&self) -> Result<String> {
        self.tokens
            .read()
            .await
            .as_ref()
            .map(|t| t.app_id.clone())
            .ok_or_else(|| ApiError::BundleExtractionError("Client not initialized".to_string()))
    }

    /// Get HTTP client reference
    pub fn get_http(&self) -> &Client {
        &self.http
    }

    /// The client every Qobuz SERVICE request takes. Never fails.
    pub(crate) fn http(&self) -> Result<&Client> {
        Ok(&self.http)
    }

    /// Get validated secret (validates on first use)
    pub(crate) async fn secret(&self) -> Result<String> {
        // Check if we already have a validated secret
        if let Some(secret) = self.validated_secret.read().await.clone() {
            return Ok(secret);
        }

        // Need to validate secrets
        let tokens = self.tokens.read().await;
        let tokens = tokens
            .as_ref()
            .ok_or_else(|| ApiError::BundleExtractionError("Client not initialized".to_string()))?;

        for secret in &tokens.secrets {
            if self.test_secret(secret).await? {
                *self.validated_secret.write().await = Some(secret.clone());
                return Ok(secret.clone());
            }
        }

        Err(ApiError::InvalidAppSecret)
    }

    /// Test if a secret is valid using a known track
    async fn test_secret(&self, secret: &str) -> Result<bool> {
        let test_track_id = 5966783u64; // Known test track
        let timestamp = get_timestamp();
        let signature = sign_get_file_url(test_track_id, 5, timestamp, secret);

        let url = endpoints::build_url(paths::TRACK_GET_FILE_URL);
        let response = self
            .http()?
            .get(&url)
            .headers(self.api_headers().await?)
            .query(&[
                ("track_id", test_track_id.to_string()),
                ("format_id", "5".to_string()),
                ("intent", "stream".to_string()),
                ("request_ts", timestamp.to_string()),
                ("request_sig", signature),
            ])
            .send()
            .await?;

        Ok(response.status() != StatusCode::BAD_REQUEST)
    }

    /// The bundle seed that CMAF request signing and key derivation run on.
    ///
    /// Same shape as [`Self::secret`]: the bundle hands over candidates, the
    /// live endpoint decides. The difference is that failing to find one is
    /// NOT fatal — `Err(NoCmafSeed)` means every CMAF entry point falls back
    /// to the legacy `/track/getFileUrl` path, which needs no seed at all.
    ///
    /// The winner is registered with `qbz_log::register_secret` before it is
    /// returned, so it cannot reach a log line from any caller.
    pub(crate) async fn cmaf_seed(&self) -> Result<String> {
        if let Some(seed) = self.validated_cmaf_seed.read().await.clone() {
            return Ok(seed);
        }
        if *self.cmaf_seed_probe_done.read().await {
            return Err(ApiError::NoCmafSeed);
        }

        // Clone the candidates and drop the guard: the probes below are network
        // round-trips, and holding the token lock across them would block a
        // background bundle refresh for the duration.
        let candidates: Vec<String> = {
            let tokens = self.tokens.read().await;
            let tokens = tokens.as_ref().ok_or_else(|| {
                ApiError::BundleExtractionError("Client not initialized".to_string())
            })?;
            cmaf_seed_candidates(tokens)
        };

        if candidates.is_empty() {
            *self.cmaf_seed_probe_done.write().await = true;
            log::info!("[CMAF] Bundle exposed no seed candidates; CMAF unavailable");
            return Err(ApiError::NoCmafSeed);
        }

        for (index, seed) in candidates.iter().enumerate() {
            // An Err here is an INCONCLUSIVE answer (403, auth, transport), not
            // a rejection. Propagate without latching `probe_done`, so a probe
            // that ran during an outage is retried later instead of disabling
            // CMAF for the life of the process.
            if self.test_cmaf_seed(seed).await? {
                log::info!(
                    "[CMAF] Seed candidate {}/{} accepted by session/start",
                    index + 1,
                    candidates.len()
                );
                qbz_log::register_secret(seed.clone());
                *self.validated_cmaf_seed.write().await = Some(seed.clone());
                *self.cmaf_seed_probe_done.write().await = true;
                return Ok(seed.clone());
            }
        }

        *self.cmaf_seed_probe_done.write().await = true;
        log::info!(
            "[CMAF] None of the {} bundle seed candidates signed a session/start; \
             falling back to the legacy path for this session",
            candidates.len()
        );
        Err(ApiError::NoCmafSeed)
    }

    /// Probe one CMAF seed candidate by signing a real `session/start`.
    ///
    /// `Ok(true)` accepted, `Ok(false)` rejected (a bad signature is a 400,
    /// same convention as [`Self::test_secret`]), `Err` inconclusive — the
    /// caller must stop rather than walk the rest of the list, because a 403 or
    /// an auth failure answers every candidate identically and firing the
    /// remaining probes would feed the 403 breaker for nothing (issue #637).
    async fn test_cmaf_seed(&self, seed: &str) -> Result<bool> {
        self.forbidden_guard()?;
        let timestamp = get_timestamp();
        let sig = sign_session_start(timestamp, seed);
        let url = endpoints::build_url(paths::SESSION_START);

        let response = self
            .http()?
            .post(&url)
            .headers(self.authenticated_headers().await?)
            .form(&[
                ("profile", "qbz-1"),
                ("request_ts", &timestamp.to_string()),
                ("request_sig", &sig),
            ])
            .send()
            .await?;

        let status = response.status();
        // Feed the breaker only on the conclusive answers. A 400 is this
        // probe's expected "no", and must not count as either.
        if status.is_success() {
            self.note_forbidden_status(status);
            return Ok(true);
        }
        if status == StatusCode::BAD_REQUEST {
            return Ok(false);
        }
        self.note_forbidden_status(status);
        if status == StatusCode::FORBIDDEN {
            let preview = body_preview(response).await;
            return Err(ApiError::Forbidden(preview));
        }
        Err(ApiError::ApiResponse(format!(
            "session/start seed probe failed with status {}",
            status
        )))
    }

    /// Get user auth token header value
    pub async fn auth_token(&self) -> Result<String> {
        self.session
            .read()
            .await
            .as_ref()
            .map(|s| s.user_auth_token.clone())
            .ok_or_else(|| ApiError::AuthenticationError("Not logged in".to_string()))
    }

    // === Header helpers ===

    /// Set (or clear) the Bearer credential for account-less operation. The
    /// user session, when present, always outranks it.
    pub async fn set_bearer_api_token(&self, jwt: Option<String>) {
        *self.bearer_api_jwt.write().await = jwt;
    }

    /// Build standard API headers.
    /// Always includes X-App-Id. Includes X-User-Auth-Token when logged in,
    /// else `Authorization: Bearer` when a pairing credential is installed.
    async fn api_headers(&self) -> Result<reqwest::header::HeaderMap> {
        use reqwest::header::{HeaderMap, HeaderValue};
        let mut headers = HeaderMap::new();

        let app_id = self.app_id().await?;
        headers.insert(
            "X-App-Id",
            HeaderValue::from_str(&app_id).map_err(|_| ApiError::InvalidAppId)?,
        );

        if let Ok(token) = self.auth_token().await {
            if let Ok(val) = HeaderValue::from_str(&token) {
                headers.insert("X-User-Auth-Token", val);
            }
        } else if let Some(jwt) = self.bearer_api_jwt.read().await.as_deref() {
            if let Ok(val) = HeaderValue::from_str(&format!("Bearer {jwt}")) {
                headers.insert("Authorization", val);
            }
        }

        Ok(headers)
    }

    /// Build headers that REQUIRE a credential: the user session's
    /// X-User-Auth-Token, or the pairing Bearer token when not logged in.
    /// Fails when neither exists.
    pub(crate) async fn authenticated_headers(&self) -> Result<reqwest::header::HeaderMap> {
        use reqwest::header::{HeaderMap, HeaderValue};
        let mut headers = HeaderMap::new();

        let app_id = self.app_id().await?;
        headers.insert(
            "X-App-Id",
            HeaderValue::from_str(&app_id).map_err(|_| ApiError::InvalidAppId)?,
        );

        match self.auth_token().await {
            Ok(token) => {
                headers.insert(
                    "X-User-Auth-Token",
                    HeaderValue::from_str(&token).map_err(|_| {
                        ApiError::AuthenticationError("Invalid auth token format".into())
                    })?,
                );
            }
            Err(err) => {
                let jwt = self.bearer_api_jwt.read().await.clone().ok_or(err)?;
                headers.insert(
                    "Authorization",
                    HeaderValue::from_str(&format!("Bearer {jwt}")).map_err(|_| {
                        ApiError::AuthenticationError("Invalid bearer token format".into())
                    })?,
                );
            }
        }

        Ok(headers)
    }

    /// Build a signed GET request. Computes request_sig from the endpoint method name
    /// and query params, then appends request_ts + request_sig to the query.
    /// `method_name` is the endpoint path without slashes, e.g. "albumget".
    async fn signed_get(
        &self,
        url: &str,
        method_name: &str,
        params: &[(&str, String)],
    ) -> Result<reqwest::Response> {
        let timestamp = get_timestamp();
        let secret = self.secret().await?;
        let kv: Vec<(&str, &str)> = params.iter().map(|(k, v)| (*k, v.as_str())).collect();
        let sig = sign_request(method_name, &kv, timestamp, &secret);
        let ts_str = timestamp.to_string();

        let mut query_params: Vec<(&str, &str)> = kv;
        query_params.push(("request_ts", &ts_str));
        query_params.push(("request_sig", &sig));

        let response = self
            .http()?
            .get(url)
            .headers(self.api_headers().await?)
            .query(&query_params)
            .send()
            .await?;
        Ok(response)
    }

    // === Search endpoints ===

    /// Get an artist's tracks (public endpoint via artist/get?extra=tracks)
    pub async fn get_artist_tracks(
        &self,
        artist_id: u64,
        limit: u32,
        offset: u32,
    ) -> Result<TracksContainer> {
        let url = endpoints::build_url(paths::ARTIST_GET);
        let locale = self.locale().await;

        let http_response = self
            .signed_get(
                &url,
                "artistget",
                &[
                    ("artist_id", artist_id.to_string()),
                    ("extra", "tracks".to_string()),
                    ("lang", locale),
                    ("limit", limit.to_string()),
                    ("offset", offset.to_string()),
                ],
            )
            .await?;
        log::debug!(
            "[API] get_artist_tracks({}) status={}",
            artist_id,
            http_response.status()
        );
        let response: Value = http_response.json().await?;

        let tracks = response
            .get("tracks")
            .ok_or_else(|| ApiError::ApiResponse("No tracks in artist response".to_string()))?;

        Ok(serde_json::from_value(tracks.clone())?)
    }

    // === Get endpoints ===

    /// Get album by ID
    pub async fn get_album(&self, album_id: &str) -> Result<Album> {
        let url = endpoints::build_url(paths::ALBUM_GET);
        let http_response = self
            .signed_get(&url, "albumget", &[("album_id", album_id.to_string())])
            .await?;
        let status = http_response.status();
        log::debug!("[API] get_album({}) status={}", album_id, status);

        if status == StatusCode::NOT_FOUND {
            log::warn!(
                "[API] get_album({}) returned 404 — album not found",
                album_id
            );
            return Err(ApiError::ApiResponse(format!(
                "Album {} not found (404)",
                album_id
            )));
        }
        if !status.is_success() {
            log::error!("[API] get_album({}) unexpected status={}", album_id, status);
            return Err(ApiError::ApiResponse(format!(
                "get_album({}) status {}",
                album_id, status
            )));
        }

        let response: Value = http_response.json().await?;
        Ok(serde_json::from_value(response)?)
    }

    /// Get track by ID
    pub async fn get_track(&self, track_id: u64) -> Result<Track> {
        let url = endpoints::build_url(paths::TRACK_GET);
        let http_response = self
            .signed_get(&url, "trackget", &[("track_id", track_id.to_string())])
            .await?;
        let status = http_response.status();
        log::debug!("[API] get_track({}) status={}", track_id, status);

        if status == StatusCode::NOT_FOUND {
            log::warn!(
                "[API] get_track({}) returned 404 — track no longer available",
                track_id
            );
            return Err(ApiError::TrackUnavailable(track_id));
        }
        if !status.is_success() {
            log::error!("[API] get_track({}) unexpected status={}", track_id, status);
            return Err(ApiError::ApiResponse(format!(
                "get_track({}) status {}",
                track_id, status
            )));
        }

        let response: Value = http_response.json().await?;
        Ok(serde_json::from_value(response)?)
    }

    /// Fetch full Track objects for a batch of track IDs.
    /// Uses the `track/getList` endpoint, which caps at 50 IDs per call,
    /// so larger inputs are split into 50-ID windows and fetched serially.
    /// Input order is preserved in the returned vector.
    pub async fn get_tracks_batch(&self, track_ids: &[u64]) -> Result<Vec<Track>> {
        const MAX_PER_CALL: usize = 50;

        if track_ids.is_empty() {
            return Ok(Vec::new());
        }

        if track_ids.len() <= MAX_PER_CALL {
            return self.get_tracks_batch_chunk(track_ids).await;
        }

        log::debug!(
            "[API] get_tracks_batch chunking {} IDs into {}-windows",
            track_ids.len(),
            MAX_PER_CALL
        );
        let mut all = Vec::with_capacity(track_ids.len());
        for chunk in track_ids.chunks(MAX_PER_CALL) {
            let mut tracks = self.get_tracks_batch_chunk(chunk).await?;
            all.append(&mut tracks);
        }
        Ok(all)
    }

    /// Single `track/getList` POST. Caller is responsible for keeping
    /// `track_ids.len() <= 50` — `get_tracks_batch` handles that.
    async fn get_tracks_batch_chunk(&self, track_ids: &[u64]) -> Result<Vec<Track>> {
        let url = endpoints::build_url(paths::TRACK_GET_LIST);
        let headers = self.api_headers().await?;
        let timestamp = get_timestamp();
        let secret = self.secret().await?;
        let ids_str: String = track_ids
            .iter()
            .map(|id| id.to_string())
            .collect::<Vec<_>>()
            .join(",");
        let sig = sign_request(
            "trackgetList",
            &[("tracks_id", &ids_str)],
            timestamp,
            &secret,
        );

        let body = serde_json::json!({ "tracks_id": track_ids });
        log::debug!("[API] get_tracks_batch POST ({} IDs)", track_ids.len());

        let http_response = self
            .http()?
            .post(&url)
            .headers(headers)
            .query(&[("request_ts", timestamp.to_string()), ("request_sig", sig)])
            .json(&body)
            .send()
            .await?;

        let status = http_response.status();
        log::debug!("[API] get_tracks_batch POST status={}", status);

        let value: Value = http_response.json().await?;

        // Response: { "tracks": { "total": N, "items": [...] } }
        let items = value
            .get("tracks")
            .and_then(|t| t.get("items"))
            .ok_or_else(|| {
                let preview = serde_json::to_string(&value)
                    .unwrap_or_default()
                    .chars()
                    .take(500)
                    .collect::<String>();
                ApiError::ApiResponse(format!(
                    "Missing tracks.items in getList response: {}",
                    preview
                ))
            })?;

        let tracks: Vec<Track> = serde_json::from_value(items.clone())?;
        log::debug!("[API] get_tracks_batch returned {} tracks", tracks.len());
        Ok(tracks)
    }

    /// Get playlist by ID (paginates automatically to fetch all tracks)
    ///
    /// After the first page, remaining pages are fetched concurrently
    /// since we know the total track count from the first response.
    pub async fn get_playlist(&self, playlist_id: u64) -> Result<Playlist> {
        let url = endpoints::build_url(paths::PLAYLIST_GET);
        const PAGE_SIZE: u32 = 500;

        let start = std::time::Instant::now();

        // First page — gives us metadata + total track count
        let http_response = self
            .signed_get(
                &url,
                "playlistget",
                &[
                    ("playlist_id", playlist_id.to_string()),
                    ("limit", PAGE_SIZE.to_string()),
                    ("offset", "0".to_string()),
                    ("extra", "tracks".to_string()),
                ],
            )
            .await?;
        log::debug!(
            "[API] get_playlist({}) status={}",
            playlist_id,
            http_response.status()
        );
        let response: Value = http_response.json().await?;
        let mut playlist: Playlist = serde_json::from_value(response)?;

        // Fetch remaining pages concurrently
        if let Some(ref mut container) = playlist.tracks {
            let total = container.total;
            let fetched = container.items.len() as u32;

            if fetched < total {
                // Build all remaining page offsets
                let offsets: Vec<u32> = (fetched..total).step_by(PAGE_SIZE as usize).collect();
                log::debug!(
                    "[API] get_playlist({}) fetching {} remaining pages concurrently ({}/{})",
                    playlist_id,
                    offsets.len(),
                    fetched,
                    total
                );

                // Prepare headers and per-page signatures for concurrent requests
                let headers = self.api_headers().await?;
                let secret = self.secret().await.unwrap_or_default();

                let gated_http = self.http()?;

                // Launch all page requests concurrently
                let futures: Vec<_> = offsets
                    .iter()
                    .map(|&offset| {
                        let http = gated_http;
                        let url = &url;
                        let headers = headers.clone();
                        let pid = playlist_id.to_string();
                        let limit = PAGE_SIZE.to_string();
                        let offset_str = offset.to_string();
                        let ts = get_timestamp();
                        let sig = sign_request(
                            "playlistget",
                            &[
                                ("extra", "tracks"),
                                ("limit", &limit),
                                ("offset", &offset_str),
                                ("playlist_id", &pid),
                            ],
                            ts,
                            &secret,
                        );
                        let ts_str = ts.to_string();
                        async move {
                            let resp = http
                                .get(url)
                                .headers(headers)
                                .query(&[
                                    ("playlist_id", pid.as_str()),
                                    ("limit", limit.as_str()),
                                    ("offset", offset_str.as_str()),
                                    ("extra", "tracks"),
                                    ("request_ts", ts_str.as_str()),
                                    ("request_sig", sig.as_str()),
                                ])
                                .send()
                                .await?;
                            let value: Value = resp.json().await?;
                            let page: Playlist = serde_json::from_value(value)?;
                            Ok::<_, anyhow::Error>((offset, page))
                        }
                    })
                    .collect();

                let results = futures_util::future::join_all(futures).await;

                // Collect results sorted by offset to maintain track order
                let mut pages: Vec<(u32, Playlist)> = Vec::new();
                for result in results {
                    match result {
                        Ok(page) => pages.push(page),
                        Err(e) => {
                            log::warn!(
                                "[API] get_playlist({}) page fetch failed: {}",
                                playlist_id,
                                e
                            );
                            // Continue with what we have
                        }
                    }
                }
                pages.sort_by_key(|(offset, _)| *offset);

                // Append tracks in order
                for (_, page_playlist) in pages {
                    if let Some(page_tracks) = page_playlist.tracks {
                        if !page_tracks.items.is_empty() {
                            container.items.extend(page_tracks.items);
                        }
                    }
                }
            }
        }

        let elapsed = start.elapsed();
        log::debug!(
            "[API] get_playlist({}) complete: {} tracks in {:.2}s",
            playlist_id,
            playlist.tracks.as_ref().map(|t| t.items.len()).unwrap_or(0),
            elapsed.as_secs_f64()
        );

        Ok(playlist)
    }

    // === Authenticated endpoints ===

    /// Get stream URL for a track (requires auth + signature)
    pub async fn get_stream_url(&self, track_id: u64, quality: Quality) -> Result<StreamUrl> {
        // Back off before the network if the 403 breaker is open (issue #637).
        self.forbidden_guard()?;
        log::info!(
            "Getting stream URL for track {} with quality {:?}",
            track_id,
            quality
        );
        let url = endpoints::build_url(paths::TRACK_GET_FILE_URL);
        let timestamp = get_timestamp();
        log::debug!("Getting secret for signing...");
        let secret = self.secret().await?;
        log::debug!("Secret obtained, signing request...");
        let signature = sign_get_file_url(track_id, quality.id(), timestamp, &secret);

        log::debug!("Sending stream URL request...");
        let response = self
            .http()?
            .get(&url)
            .headers(self.authenticated_headers().await?)
            .query(&[
                ("track_id", track_id.to_string()),
                ("format_id", quality.id().to_string()),
                ("intent", "stream".to_string()),
                ("request_ts", timestamp.to_string()),
                ("request_sig", signature),
            ])
            .send()
            .await?;

        let status = response.status();
        log::info!("Stream URL response status: {}", status);
        // Feed the breaker: a 403 counts toward opening it; a 200 resets it.
        self.note_forbidden_status(status);
        match status {
            StatusCode::OK => {
                let json: Value = response.json().await?;
                log::debug!(
                    "Stream URL response JSON keys: {:?}",
                    json.as_object().map(|o| o.keys().collect::<Vec<_>>())
                );

                // Check for restrictions
                let restrictions: Vec<StreamRestriction> = json
                    .get("restrictions")
                    .and_then(|v| serde_json::from_value(v.clone()).ok())
                    .unwrap_or_default();

                // Validate that we got an actual URL (track may be unavailable)
                let url = json["url"].as_str().unwrap_or("").to_string();
                if url.is_empty() {
                    // Log the restriction codes for debugging
                    let restriction_codes: Vec<&str> =
                        restrictions.iter().map(|r| r.code.as_str()).collect();
                    log::warn!(
                        "Stream URL missing for track {} - restrictions: {:?}",
                        track_id,
                        restriction_codes
                    );
                    return Err(ApiError::TrackUnavailable(track_id));
                }

                let stream_url = StreamUrl {
                    url,
                    format_id: json["format_id"].as_u64().unwrap_or(0) as u32,
                    mime_type: json["mime_type"].as_str().unwrap_or("").to_string(),
                    sampling_rate: json["sampling_rate"].as_f64().unwrap_or(0.0),
                    bit_depth: json["bit_depth"].as_u64().map(|v| v as u32),
                    track_id,
                    restrictions,
                    sample: json["sample"].as_bool().unwrap_or(false),
                    duration_secs: json["duration"].as_u64(),
                    blob: json["blob"].as_str().map(str::to_string),
                };
                // A restricted answer is not what plays: the fallback goes on
                // to the next quality, which records its own.
                if !stream_url.has_restrictions() {
                    self.record_stream_grant(
                        track_id,
                        StreamGrant {
                            format_id: stream_url.format_id,
                            blob: stream_url.blob.clone(),
                            sample: stream_url.sample,
                        },
                    );
                }
                Ok(stream_url)
            }
            StatusCode::BAD_REQUEST => Err(ApiError::InvalidAppSecret),
            StatusCode::UNAUTHORIZED => Err(ApiError::AuthenticationError(
                "stream URL 401 — user auth token invalid or expired".to_string(),
            )),
            StatusCode::FORBIDDEN => {
                let preview = body_preview(response).await;
                log::warn!("Stream URL 403 for track {}{}", track_id, preview);
                Err(ApiError::Forbidden(preview))
            }
            status => Err(ApiError::ApiResponse(format!(
                "Unexpected status: {}",
                status
            ))),
        }
    }

    /// Get stream URL with quality fallback
    pub async fn get_stream_url_with_fallback(
        &self,
        track_id: u64,
        preferred: Quality,
    ) -> Result<StreamUrl> {
        log::info!(
            "Getting stream URL with fallback for track {}, preferred quality: {:?}",
            track_id,
            preferred
        );
        let qualities = Quality::fallback_order();
        let start_idx = qualities.iter().position(|q| *q == preferred).unwrap_or(0);

        let mut track_unavailable = false;

        for quality in &qualities[start_idx..] {
            log::info!("Trying quality: {:?}", quality);
            match self.get_stream_url(track_id, *quality).await {
                Ok(url) if !url.has_restrictions() => {
                    if url.sample {
                        let codes: Vec<&str> =
                            url.restrictions.iter().map(|r| r.code.as_str()).collect();
                        log::warn!(
                            "Track {} is a {}s PREVIEW, not the track (format_id={}, restrictions: {:?})",
                            track_id,
                            url.duration_secs.unwrap_or(0),
                            url.format_id,
                            codes
                        );
                    } else {
                        log::info!(
                            "Got stream URL for quality {:?}: format_id={} {}",
                            quality,
                            url.format_id,
                            url.mime_type
                        );
                    }
                    return Ok(url);
                }
                Ok(_) => {
                    log::info!("Quality {:?} has restrictions, trying next", quality);
                    continue;
                }
                Err(ApiError::InvalidAppSecret) => {
                    log::error!("Invalid app secret");
                    return Err(ApiError::InvalidAppSecret);
                }
                // A 403 (or an open breaker, or a 401) is NOT a per-quality
                // restriction — every quality would 403 the same way. Abort the
                // whole fallback loop immediately instead of firing 5 more
                // requests per track and feeding the storm (issue #637).
                Err(
                    e @ (ApiError::Forbidden(_)
                    | ApiError::ForbiddenCircuitOpen(_)
                    | ApiError::AuthenticationError(_)),
                ) => {
                    log::warn!("Stream URL aborting quality fallback: {}", e);
                    return Err(e);
                }
                Err(ApiError::TrackUnavailable(_)) => {
                    // Track is completely unavailable on Qobuz
                    track_unavailable = true;
                    continue;
                }
                Err(e) => {
                    log::warn!("Quality {:?} failed: {}, trying next", quality, e);
                    continue;
                }
            }
        }

        // If all quality levels reported track unavailable, return that specific error
        if track_unavailable {
            log::error!("Track {} is no longer available on Qobuz", track_id);
            return Err(ApiError::TrackUnavailable(track_id));
        }

        log::error!("No quality available for track {}", track_id);
        Err(ApiError::NoQualityAvailable)
    }

    // === CMAF streaming endpoints ===

    /// Ensure we have a valid CMAF session, renewing if expired.
    /// Returns `(session_id, infos)` for use with file/url and key derivation.
    ///
    /// Concurrency note: this method serializes concurrent session
    /// renewals. Without that, two overlapping callers could both see
    /// "no session" on the read side, each POST /session/start, each get
    /// DIFFERENT `infos`, and the second one to finish would overwrite
    /// the first in the cache. Any `get_file_url` response whose wrapped
    /// key was tied to the first session then unwrapped with the second
    /// session's key and blew up with AES-CBC "Unpad Error" — which
    /// manifested as prefetch CMAF failures.
    ///
    /// Fix: a double-checked lock pattern on the write guard. Fast path
    /// uses a read guard; slow path acquires the write guard, re-checks
    /// under exclusive ownership, and only one caller hits the network.
    pub(crate) async fn ensure_cmaf_session(&self) -> Result<(String, String)> {
        let now = get_timestamp();

        // Fast path: existing session with > 60s left.
        {
            let guard = self.cmaf_session.read().await;
            if let Some(ref cs) = *guard {
                if cs.expires_at > now + 60 {
                    return Ok((cs.session_id.clone(), cs.infos.clone()));
                }
            }
        }

        // Slow path: take the write lock and re-check. Concurrent callers
        // end up here one at a time; after the first finishes POST
        // session/start, the rest find the freshly-populated cache and
        // return without hitting the network.
        let mut guard = self.cmaf_session.write().await;
        if let Some(ref cs) = *guard {
            if cs.expires_at > now + 60 {
                return Ok((cs.session_id.clone(), cs.infos.clone()));
            }
        }

        // We're the one task that actually starts a session. Back off before
        // the network if the 403 breaker is open (issue #637) — a cached
        // session above is still served; only the network POST is gated.
        self.forbidden_guard()?;
        // Resolved here rather than at the top of the method: the fast path
        // above serves a live session without needing a seed at all.
        //
        // This runs under the session write guard, so on a cold cache the
        // probe loop is serialized with it — which is what we want. Concurrent
        // track loads then share ONE walk of the candidate list instead of
        // each starting their own. `cmaf_seed` touches neither `cmaf_session`
        // nor anything that leads back to it, so the nesting is safe.
        let seed = self.cmaf_seed().await?;
        log::info!("[CMAF] Starting new session");
        let timestamp = get_timestamp();
        let sig = sign_session_start(timestamp, &seed);

        let url = endpoints::build_url(paths::SESSION_START);
        let response = self
            .http()?
            .post(&url)
            .headers(self.authenticated_headers().await?)
            .form(&[
                ("profile", "qbz-1"),
                ("request_ts", &timestamp.to_string()),
                ("request_sig", &sig),
            ])
            .send()
            .await?;

        let status = response.status();
        // Feed the breaker: a 403 here counts toward opening it; success resets.
        self.note_forbidden_status(status);
        if !status.is_success() {
            if status == StatusCode::FORBIDDEN {
                let preview = body_preview(response).await;
                log::warn!("[CMAF] session/start 403{}", preview);
                return Err(ApiError::Forbidden(preview));
            }
            return Err(ApiError::ApiResponse(format!(
                "session/start failed with status {}",
                status
            )));
        }

        let resp: SessionStartResponse = response.json().await?;
        let infos = resp.infos.unwrap_or_default();
        log::info!(
            "[CMAF] Session started: id={}..., expires_at={}",
            &resp.session_id[..resp.session_id.len().min(8)],
            resp.expires_at
        );

        let session_id = resp.session_id.clone();
        let infos_clone = infos.clone();

        *guard = Some(CmafSession {
            session_id: resp.session_id,
            infos,
            expires_at: resp.expires_at,
        });

        Ok((session_id, infos_clone))
    }

    /// Get CMAF segmented file URL for a track.
    ///
    /// This is the new streaming endpoint that returns encrypted CMAF segments
    /// instead of a direct file URL.
    pub(crate) async fn get_file_url(
        &self,
        track_id: u64,
        quality: Quality,
    ) -> Result<TrackFileUrl> {
        let format_id = quality.id();
        let url = endpoints::build_url(paths::FILE_URL);

        // Back off before the network if the 403 breaker is open (issue #637).
        self.forbidden_guard()?;

        // Retry transient failures (5xx / 429 / network blips) with backoff so
        // a momentary hiccup on the next track's file/url is not turned into a
        // queue skip. A real 404 → TrackUnavailable is terminal and returns
        // immediately to the (bounded) skip path. Issue #467.
        crate::retry::retry_transient(
            crate::retry::DEFAULT_MAX_ATTEMPTS,
            "CMAF file/url",
            ApiError::is_transient,
            |_attempt| {
                let url = url.clone();
                async move {
                    let (session_id, _infos) = self.ensure_cmaf_session().await?;
                    // Already settled by `ensure_cmaf_session` above — this is
                    // the cached read, not a second probe.
                    let seed = self.cmaf_seed().await?;

                    // Fresh timestamp + signature per attempt — the request
                    // signature is time-bound and would expire across retries.
                    let timestamp = get_timestamp();
                    let sig = sign_file_url(track_id, format_id, timestamp, &seed);

                    let mut headers = self.authenticated_headers().await?;
                    headers.insert(
                        "X-Session-Id",
                        reqwest::header::HeaderValue::from_str(&session_id).map_err(|_| {
                            ApiError::ApiResponse("Invalid session ID format".into())
                        })?,
                    );

                    let response = self
                        .http()?
                        .get(&url)
                        .headers(headers)
                        .query(&[
                            ("track_id", track_id.to_string()),
                            ("format_id", format_id.to_string()),
                            ("intent", "stream".to_string()),
                            ("request_ts", timestamp.to_string()),
                            ("request_sig", sig),
                        ])
                        .send()
                        .await?;

                    let status = response.status();
                    log::info!(
                        "[CMAF] file/url track_id={} format_id={} status={}",
                        track_id,
                        format_id,
                        status
                    );
                    // Feed the breaker: 403 counts toward opening it; 2xx resets.
                    self.note_forbidden_status(status);

                    if !status.is_success() {
                        let code = status.as_u16();
                        if status == reqwest::StatusCode::FORBIDDEN {
                            let preview = body_preview(response).await;
                            log::warn!("[CMAF] file/url 403 for track {}{}", track_id, preview);
                            return Err(ApiError::Forbidden(preview));
                        }
                        return Err(if code == 404 {
                            ApiError::TrackUnavailable(track_id)
                        } else if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
                            // Honor Retry-After (seconds) when the server sends it.
                            let retry_after = response
                                .headers()
                                .get(reqwest::header::RETRY_AFTER)
                                .and_then(|v| v.to_str().ok())
                                .and_then(|s| s.trim().parse::<u64>().ok())
                                .unwrap_or(2);
                            ApiError::RateLimited(retry_after)
                        } else if status.is_server_error() {
                            ApiError::ServerError(code)
                        } else {
                            ApiError::ApiResponse(format!("file/url failed with status {}", status))
                        });
                    }

                    let file_url: TrackFileUrl = response.json().await?;
                    self.record_stream_grant(
                        track_id,
                        StreamGrant {
                            format_id: file_url.format_id.unwrap_or(format_id),
                            blob: file_url.blob.clone(),
                            sample: file_url.sample,
                        },
                    );
                    log::info!(
                        "[CMAF] file/url result: segments={}, mime={:?}, sampling_rate={:?}",
                        file_url.n_segments,
                        file_url.mime_type,
                        file_url.sampling_rate
                    );

                    Ok(file_url)
                }
            },
        )
        .await
    }
}

// === Play reports (issue #21) ===

/// The two report endpoints take their bodies differently.
enum PlayReportBody {
    /// `events=<JSON array>`, form-encoded.
    Form(String),
    Json(Value),
}

impl QobuzClient {
    fn record_stream_grant(&self, track_id: u64, grant: StreamGrant) {
        if grant.blob.is_none() {
            log::debug!("[PlayReport] the stream URL for track {track_id} carried no blob");
        }
        if let Ok(mut log) = self.stream_grants.lock() {
            log.record(track_id, grant);
        }
    }

    /// What the last stream URL fetched for `track_id` granted, if this
    /// process fetched one.
    pub fn stream_grant(&self, track_id: u64) -> Option<StreamGrant> {
        self.stream_grants.lock().ok()?.get(track_id)
    }

    /// The account the reports are filed under: the logged-in user's, else
    /// the one the Connect pairing's Bearer token names.
    pub async fn reporting_user_id(&self) -> Option<u64> {
        if let Some(session) = self.session.read().await.as_ref() {
            return Some(session.user_id);
        }
        let jwt = self.bearer_api_jwt.read().await.clone()?;
        match stream_report::user_id_from_jwt(&jwt) {
            Ok(user_id) => Some(user_id),
            Err(claims) => {
                log::warn!(
                    "[PlayReport] the Connect credential names no user id (its claims: {claims:?}); \
                     reporting without one"
                );
                None
            }
        }
    }

    /// `POST /track/reportStreamingStart`. A FORM, not a JSON body: the
    /// events array travels as the `events` field, as the web player sends it.
    pub async fn report_streaming_start(&self, events: &[StreamingStart]) -> Result<()> {
        let user_id = self.reporting_user_id().await;
        let events = stream_report::start_body(events, user_id).to_string();
        self.post_play_report(
            paths::TRACK_REPORT_STREAMING_START,
            PlayReportBody::Form(events),
        )
        .await
    }

    /// `POST /track/reportStreamingEndJson`, a JSON body. `software_version`
    /// is what the report says sent it.
    pub async fn report_streaming_end(
        &self,
        events: &[StreamingEnd],
        software_version: &str,
    ) -> Result<()> {
        self.post_play_report(
            paths::TRACK_REPORT_STREAMING_END,
            PlayReportBody::Json(stream_report::end_body(events, software_version)),
        )
        .await
    }

    /// Reports wait out an open 403 breaker like everything else, but never
    /// FEED it: a report endpoint refusing us says nothing about whether
    /// streaming works, and must not be what stops the music.
    async fn post_play_report(&self, path: &str, body: PlayReportBody) -> Result<()> {
        self.forbidden_guard()?;
        let request = self
            .http()?
            .post(endpoints::build_url(path))
            .headers(self.authenticated_headers().await?)
            .timeout(std::time::Duration::from_secs(20));
        let require_success_status = matches!(body, PlayReportBody::Json(_));
        let request = match body {
            PlayReportBody::Form(events) => request.form(&[("events", events)]),
            PlayReportBody::Json(body) => request.json(&body),
        };
        let response = request.send().await?;
        let status = response.status();
        if !status.is_success() {
            let preview = body_preview(response).await;
            return Err(if status == StatusCode::TOO_MANY_REQUESTS {
                ApiError::RateLimited(30)
            } else if status.is_server_error() {
                ApiError::ServerError(status.as_u16())
            } else {
                ApiError::ApiResponse(format!("{path} answered {status}{preview}"))
            });
        }
        let text = response.text().await.unwrap_or_default();
        stream_report::check_answer(&text, require_success_status)
            .map_err(|answer| ApiError::ApiResponse(format!("{path} answered {answer}")))
    }
}

impl Default for QobuzClient {
    fn default() -> Self {
        Self::new().expect("Failed to create client")
    }
}

#[cfg(test)]
mod cmaf_seed_candidate_tests {
    use super::*;

    fn tokens(seeds: &[&str], secrets: &[&str]) -> BundleTokens {
        BundleTokens {
            app_id: "123".into(),
            secrets: secrets.iter().map(|s| s.to_string()).collect(),
            private_key: None,
            cmaf_seeds: seeds.iter().map(|s| s.to_string()).collect(),
        }
    }

    /// A pre-fix cache — secrets, no seed candidates — still gets probes. This
    /// is the Pi on 2026-09-27: CMAF off, whole 550 MB tracks downloaded into
    /// RAM, swap, and audible dropouts.
    #[test]
    fn a_seedless_cache_still_probes_the_decoded_secrets() {
        let got = cmaf_seed_candidates(&tokens(&[], &["s1", "s2", "s3"]));
        assert_eq!(got, ["s1", "s2", "s3"]);
    }

    #[test]
    fn extracted_candidates_go_first_and_nothing_is_probed_twice() {
        let got = cmaf_seed_candidates(&tokens(&["s2", "lit"], &["s1", "s2"]));
        assert_eq!(got, ["s2", "lit", "s1"]);
    }
}
