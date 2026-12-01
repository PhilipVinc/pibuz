//! Play reporting: telling Qobuz a track was streamed (issue #21).
//!
//! The official players make two calls per play, and this module builds both:
//!
//! - `POST /track/reportStreamingStart` when a track starts, a JSON array of
//!   `{track_id, date, user_id, format_id}`. It is what Qobuz's own Last.fm
//!   scrobbling hangs off.
//! - `POST /track/reportStreamingEndJson` when it stops, a JSON object holding
//!   one event per play — `{blob, track_context_uuid, start_stream, online,
//!   local, duration}` — and the `renderer_context` that sent it. The `blob` is
//!   the opaque one the stream URL came with; the event names no track id, so
//!   the blob is what says which stream this was.
//!
//! The shapes are the web player's, as read from its traffic. Nothing here
//! decides WHEN a play starts or ends: that is the daemon's listen tracker.
//!
//! What this module does keep is the [`GrantLog`]: the format and blob of
//! every stream URL this process was handed, by track. A play is reported
//! only if its track is in it, which is what limits reporting to audio this
//! process really streamed from Qobuz — not a 30 s preview, and not a track
//! that came from anywhere else.

use std::collections::VecDeque;
use std::time::SystemTime;

use serde_json::{json, Value};

/// What a stream URL said about the stream it opened.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamGrant {
    /// The format actually granted (5 MP3, 6 CD, 7 Hi-Res, 27 Hi-Res > 96 kHz),
    /// which can be below the one asked for.
    pub format_id: u32,
    /// The opaque `blob` the end-of-stream report hands back, when the
    /// response carried one.
    pub blob: Option<String>,
    /// The URL is a preview, not the track. Previews are not reported.
    pub sample: bool,
}

/// How many grants are remembered. A grant is a few hundred bytes, and the
/// track it belongs to can be replayed from the playback cache long after its
/// stream URL was fetched — but only within this process, whose cache is wiped
/// at startup. This comfortably outlasts that cache.
const GRANT_LOG_LEN: usize = 1024;

/// The latest [`StreamGrant`] per track, oldest evicted first.
#[derive(Debug, Default)]
pub(crate) struct GrantLog {
    entries: VecDeque<(u64, StreamGrant)>,
}

impl GrantLog {
    pub(crate) fn record(&mut self, track_id: u64, grant: StreamGrant) {
        self.entries.retain(|(id, _)| *id != track_id);
        if self.entries.len() >= GRANT_LOG_LEN {
            self.entries.pop_front();
        }
        self.entries.push_back((track_id, grant));
    }

    pub(crate) fn get(&self, track_id: u64) -> Option<StreamGrant> {
        self.entries
            .iter()
            .rev()
            .find(|(id, _)| *id == track_id)
            .map(|(_, grant)| grant.clone())
    }
}

/// One `reportStreamingStart` event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamingStart {
    pub track_id: u64,
    /// When the track started, in unix seconds.
    pub date: u64,
    pub format_id: u32,
}

/// One `reportStreamingEndJson` event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamingEnd {
    /// Not sent: the blob identifies the stream. Kept for the logs.
    pub track_id: u64,
    pub blob: String,
    pub track_context_uuid: String,
    pub started: SystemTime,
    /// Seconds actually listened, pauses excluded.
    pub duration_secs: u64,
}

pub(crate) fn start_body(events: &[StreamingStart], user_id: Option<u64>) -> Value {
    Value::Array(
        events
            .iter()
            .map(|event| {
                let mut body = json!({
                    "track_id": event.track_id,
                    "date": event.date,
                    "format_id": event.format_id,
                });
                if let Some(user_id) = user_id {
                    body["user_id"] = json!(user_id);
                }
                body
            })
            .collect(),
    )
}

pub(crate) fn end_body(events: &[StreamingEnd], software_version: &str) -> Value {
    json!({
        "events": events
            .iter()
            .map(|event| json!({
                "blob": event.blob,
                "track_context_uuid": event.track_context_uuid,
                "start_stream": iso_8601_millis(event.started),
                "online": true,
                "local": false,
                "duration": event.duration_secs,
            }))
            .collect::<Vec<_>>(),
        "renderer_context": { "software_version": software_version },
    })
}

/// Whether a 2xx answer to a report says it was taken. Qobuz answers
/// `{"status": "success"}`; any other `status` is a refusal however the
/// request was answered. `require_status` is for the end report, whose answer
/// is only a yes when it says so. `Err` holds the start of the answer, for
/// the log.
pub(crate) fn check_answer(body: &str, require_status: bool) -> std::result::Result<(), String> {
    let status = serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|answer| answer.get("status")?.as_str().map(str::to_string));
    match status.as_deref() {
        Some("success") => Ok(()),
        None if !require_status => Ok(()),
        _ => {
            let body = body.trim();
            Err(if body.is_empty() {
                "<empty body>".to_string()
            } else {
                body.chars().take(200).collect()
            })
        }
    }
}

/// `2026-11-17T00:58:36.642Z`, the web player's form.
fn iso_8601_millis(at: SystemTime) -> String {
    chrono::DateTime::<chrono::Utc>::from(at)
        .format("%Y-%m-%dT%H:%M:%S%.3fZ")
        .to_string()
}

/// The claims a Qobuz JWT might carry the account id under, most specific
/// first. The Connect pairing credential carries it as `quid` (seen on a Pi,
/// 2026-12-01: its claims are `exp`, `iat`, `iss`, `qaid`, `quid`); the rest
/// are guesses for tokens not seen yet, `sub` being the JWT standard's.
const USER_ID_CLAIMS: [&str; 5] = ["quid", "user_id", "userId", "uid", "sub"];

/// The account id in a JWT's claims, without verifying the token — it is our
/// own credential, and this only reads who it says it is.
///
/// `Err` carries the claim NAMES the token does have (never their values), so a
/// token that hides the id somewhere else can be recognised from a log line.
pub(crate) fn user_id_from_jwt(jwt: &str) -> std::result::Result<u64, Vec<String>> {
    use base64::Engine;
    let claims = jwt
        .split('.')
        .nth(1)
        .and_then(|payload| {
            base64::engine::general_purpose::URL_SAFE_NO_PAD
                .decode(payload.trim_end_matches('='))
                .ok()
        })
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok());
    let Some(Value::Object(claims)) = claims else {
        return Err(Vec::new());
    };
    USER_ID_CLAIMS
        .iter()
        .find_map(|name| match claims.get(*name)? {
            Value::Number(number) => number.as_u64(),
            Value::String(text) => text.parse().ok(),
            _ => None,
        })
        .ok_or_else(|| claims.keys().cloned().collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn grant(format_id: u32) -> StreamGrant {
        StreamGrant {
            format_id,
            blob: Some(format!("blob-{format_id}")),
            sample: false,
        }
    }

    #[test]
    fn the_latest_grant_for_a_track_wins_and_the_oldest_track_goes_first() {
        let mut log = GrantLog::default();
        log.record(1, grant(6));
        log.record(1, grant(27));
        assert_eq!(log.get(1), Some(grant(27)));
        assert_eq!(log.entries.len(), 1);

        for track_id in 2..=GRANT_LOG_LEN as u64 + 1 {
            log.record(track_id, grant(7));
        }
        assert_eq!(log.entries.len(), GRANT_LOG_LEN);
        assert_eq!(log.get(1), None, "the oldest track is evicted");
        assert_eq!(log.get(2), Some(grant(7)));
    }

    #[test]
    fn a_start_report_is_the_web_players_array() {
        let events = [StreamingStart {
            track_id: 461_806_991,
            date: 1_794_877_141,
            format_id: 7,
        }];
        assert_eq!(
            start_body(&events, Some(42)),
            json!([{"track_id": 461_806_991, "date": 1_794_877_141, "user_id": 42, "format_id": 7}])
        );
        assert_eq!(
            start_body(&events, None),
            json!([{"track_id": 461_806_991, "date": 1_794_877_141, "format_id": 7}]),
            "an unknown user is left out, not sent as null"
        );
    }

    #[test]
    fn an_end_report_is_the_web_players_object() {
        let started = SystemTime::UNIX_EPOCH + Duration::from_millis(1_794_877_116_642);
        let events = [StreamingEnd {
            track_id: 1,
            blob: "opaque".into(),
            track_context_uuid: "3a3f07cd-f376-4276-9323-26330ff561df".into(),
            started,
            duration_secs: 4,
        }];
        assert_eq!(
            end_body(&events, "pibuz-1.2.3"),
            json!({
                "events": [{
                    "blob": "opaque",
                    "track_context_uuid": "3a3f07cd-f376-4276-9323-26330ff561df",
                    "start_stream": "2026-11-17T00:58:36.642Z",
                    "online": true,
                    "local": false,
                    "duration": 4,
                }],
                "renderer_context": { "software_version": "pibuz-1.2.3" },
            })
        );
    }

    #[test]
    fn only_a_success_status_is_a_yes() {
        assert_eq!(check_answer(r#"{"status":"success"}"#, true), Ok(()));
        assert_eq!(check_answer(r#"{"status":"success"}"#, false), Ok(()));
        assert!(check_answer(r#"{"status":"error","code":400}"#, false).is_err());
        assert!(
            check_answer("", true).is_err(),
            "an end report is only taken when the answer says so"
        );
        assert!(check_answer(r#"{"ok":1}"#, true).is_err());
        assert_eq!(
            check_answer("", false),
            Ok(()),
            "a start report answered 2xx without a status was taken"
        );
    }

    fn jwt(claims: Value) -> String {
        use base64::Engine;
        let engine = base64::engine::general_purpose::URL_SAFE_NO_PAD;
        format!(
            "{}.{}.sig",
            engine.encode(br#"{"alg":"HS256"}"#),
            engine.encode(claims.to_string())
        )
    }

    #[test]
    fn the_user_id_is_read_from_the_tokens_claims() {
        assert_eq!(
            user_id_from_jwt(&jwt(json!({"user_id": 1705826}))),
            Ok(1705826)
        );
        assert_eq!(
            user_id_from_jwt(&jwt(json!({"sub": "1705826"}))),
            Ok(1705826)
        );
        assert_eq!(
            user_id_from_jwt(&jwt(json!({"user_id": 7, "sub": "other"}))),
            Ok(7),
            "the specific claim outranks the generic one"
        );
        assert_eq!(
            user_id_from_jwt(&jwt(json!({"exp": 1, "qaid": 2, "quid": 1705826}))),
            Ok(1705826),
            "the Connect credential's shape"
        );
    }

    #[test]
    fn a_token_without_one_names_its_claims_but_not_their_values() {
        assert_eq!(
            user_id_from_jwt(&jwt(json!({"exp": 1, "secret": "s3cr3t"}))),
            Err(vec!["exp".to_string(), "secret".to_string()])
        );
        assert_eq!(user_id_from_jwt("not a jwt"), Err(Vec::new()));
    }
}
