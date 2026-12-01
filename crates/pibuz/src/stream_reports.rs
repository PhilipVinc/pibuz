// crates/pibuz/src/stream_reports.rs — tell Qobuz what was played (issue #21).
//
// The official players report every play twice: `reportStreamingStart` as a
// track starts (it is what Qobuz's Last.fm scrobbling hangs off) and
// `reportStreamingEndJson` when it stops, with how long it was listened to.
// This is the daemon's side of that; the requests themselves are
// `qbz_qobuz::stream_report`.
//
// Two tasks. The TRACKER samples the player once a second and folds the samples
// into listens (`ListenTracker`, pure, unit-tested below): a listen starts when
// a track is first heard playing, accumulates only the time it plays, and ends
// when another track takes over, the same track starts over (repeat-one), or
// playback has been paused or stopped for `PAUSE_ENDS_LISTEN`. Sampling rather
// than bus events because the samples carry the track id every time; the bus's
// state and position events do not, and miss repeat-one entirely.
//
// The SENDER posts what the tracker produces, `BATCH` events a request, and
// keeps what failed for a retry with backoff — in memory only, bounded, gone on
// restart, the way the playback cache is. A listen of no measurable length is
// not reported, and none is reported as longer than its track.
//
// Only a track whose stream URL this process fetched is reported, with the
// format and blob that URL came with (`QobuzClient::stream_grant`): that is
// what keeps previews and anything that did not stream from Qobuz out. A play
// whose URL carried no blob gets its start report and no end report — the end
// event names no track, the blob is what identifies it.
//
// Both tasks hold only a Weak<AppRuntime>, upgraded per tick, and are stopped
// and joined ahead of `drop(booted)` like the events bridge (#521). Stopping
// ends the listen in progress and gives the sender one bounded try at it
// (`SHUTDOWN_FLUSH`): on moOde every renderer toggle restarts the daemon.
use std::collections::VecDeque;
use std::sync::{Arc, OnceLock, Weak};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use qbz_app::shell::AppRuntime;
use qbz_qobuz::stream_report::{StreamGrant, StreamingEnd, StreamingStart};
use qbz_qobuz::ApiError;
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;

use crate::adapter::DaemonAdapter;
use crate::qconnect::QconnectControl;

type Runtime = Arc<AppRuntime<DaemonAdapter>>;

/// How often the tracker samples the player. It is also the resolution of a
/// listen's length.
const SAMPLE_EVERY: Duration = Duration::from_secs(1);
/// A pause or stop this long ends the listen; playing on afterwards is a new
/// one. Short enough that a stopped queue's end report goes out, long enough
/// that answering the door is not a second play.
const PAUSE_ENDS_LISTEN: Duration = Duration::from_secs(10 * 60);
/// Within this many seconds of both ends of a track, a jump from its end back
/// to its start is the track starting over rather than a seek.
const RESTART_MARGIN_SECS: u64 = 5;
/// Reports held for a retry, per kind. Beyond it the oldest is dropped.
const MAX_PENDING: usize = 200;
/// Events per request, as the web player batches its end reports.
const BATCH: usize = 20;
/// How long shutdown waits for the last reports to go out before it gives up
/// on them. moOde restarts the daemon on every renderer toggle, and the play in
/// progress has no other chance to be reported. Kept SHORT: moOde's
/// `stopQobuz` SIGKILLs the daemon 3 s after its SIGTERM, and the rest of the
/// shutdown — releasing the audio device ahead of the #521 pair — must still
/// fit in that window. A report is two small POSTs; a second is plenty when
/// Qobuz is reachable, and losing one play is the cheaper failure.
const SHUTDOWN_FLUSH: Duration = Duration::from_secs(1);
const FIRST_RETRY: Duration = Duration::from_secs(30);
const MAX_RETRY: Duration = Duration::from_secs(10 * 60);

/// What the player says, once a tick.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Sample {
    pub(crate) track_id: u64,
    pub(crate) is_playing: bool,
    pub(crate) position_secs: u64,
    pub(crate) duration_secs: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ListenEdge {
    Started {
        track_id: u64,
        at: SystemTime,
    },
    Ended {
        track_id: u64,
        started: SystemTime,
        listened_secs: u64,
    },
}

#[derive(Debug)]
struct Listen {
    track_id: u64,
    started: SystemTime,
    listened: Duration,
    /// The previous sample, and whether it was playing: the time since it is
    /// counted at THAT state.
    last_at: Instant,
    playing: bool,
    paused_since: Option<Instant>,
    last_position_secs: u64,
    /// The track's length as last sampled; 0 while unknown.
    duration_secs: u64,
}

impl Listen {
    /// Never longer than the track: a seek back replays part of it, and that
    /// is still one play of it.
    fn end(self) -> ListenEdge {
        let listened_secs = self.listened.as_secs_f64().round() as u64;
        ListenEdge::Ended {
            track_id: self.track_id,
            started: self.started,
            listened_secs: match self.duration_secs {
                0 => listened_secs,
                duration => listened_secs.min(duration),
            },
        }
    }
}

/// Folds player samples into listens. See the module comment.
#[derive(Debug, Default)]
pub(crate) struct ListenTracker {
    current: Option<Listen>,
}

impl ListenTracker {
    pub(crate) fn observe(
        &mut self,
        sample: Sample,
        now: Instant,
        wall: SystemTime,
    ) -> Vec<ListenEdge> {
        let mut edges = Vec::new();
        if let Some(listen) = self.current.as_mut() {
            if listen.playing {
                listen.listened += now.saturating_duration_since(listen.last_at);
            }
            listen.last_at = now;
            let other_track = sample.track_id != listen.track_id;
            let started_over = !other_track
                && sample.duration_secs > 0
                && listen.last_position_secs + RESTART_MARGIN_SECS >= sample.duration_secs
                && sample.position_secs <= RESTART_MARGIN_SECS
                && sample.position_secs + RESTART_MARGIN_SECS < listen.last_position_secs;
            let idle_too_long = !sample.is_playing
                && listen
                    .paused_since
                    .is_some_and(|since| now.saturating_duration_since(since) >= PAUSE_ENDS_LISTEN);
            if other_track || started_over || idle_too_long {
                if let Some(ended) = self.current.take() {
                    edges.push(ended.end());
                }
            } else {
                if sample.is_playing {
                    listen.paused_since = None;
                } else if listen.paused_since.is_none() {
                    listen.paused_since = Some(now);
                }
                listen.playing = sample.is_playing;
                listen.last_position_secs = sample.position_secs;
                if sample.duration_secs > 0 {
                    listen.duration_secs = sample.duration_secs;
                }
            }
        }
        if self.current.is_none() && sample.is_playing && sample.track_id != 0 {
            self.current = Some(Listen {
                track_id: sample.track_id,
                started: wall,
                listened: Duration::ZERO,
                last_at: now,
                playing: true,
                paused_since: None,
                last_position_secs: sample.position_secs,
                duration_secs: sample.duration_secs,
            });
            edges.push(ListenEdge::Started {
                track_id: sample.track_id,
                at: wall,
            });
        }
        edges
    }

    /// End the listen in progress, if any, counting the time since the last
    /// sample when it was playing. For shutdown.
    pub(crate) fn finish(&mut self, now: Instant) -> Option<ListenEdge> {
        let mut listen = self.current.take()?;
        if listen.playing {
            listen.listened += now.saturating_duration_since(listen.last_at);
        }
        Some(listen.end())
    }
}

#[derive(Debug)]
enum Outgoing {
    Start(StreamingStart),
    End(StreamingEnd),
}

/// The two tasks; see [`StreamReporter::shutdown`].
pub(crate) struct StreamReporter {
    stop: oneshot::Sender<()>,
    tracker: JoinHandle<()>,
    sender: JoinHandle<()>,
}

impl StreamReporter {
    /// Stop both and join them, ahead of `drop(booted)` (#521).
    ///
    /// The tracker ends the listen in progress, which is then reported along
    /// with anything still held for a retry — once, within `SHUTDOWN_FLUSH`.
    /// What does not make it is lost, as it is on any restart.
    pub(crate) async fn shutdown(self) {
        let Self {
            stop,
            mut tracker,
            mut sender,
        } = self;
        let _ = stop.send(());
        let deadline = tokio::time::Instant::now() + SHUTDOWN_FLUSH;
        if tokio::time::timeout_at(deadline, &mut tracker)
            .await
            .is_err()
        {
            tracker.abort();
            let _ = tracker.await;
        }
        if tokio::time::timeout_at(deadline, &mut sender)
            .await
            .is_err()
        {
            log::info!("[PlayReport] Shutting down with reports unsent");
            sender.abort();
            let _ = sender.await;
        }
    }
}

pub(crate) fn spawn(runtime: &Runtime, qconnect: Arc<OnceLock<QconnectControl>>) -> StreamReporter {
    let (tx, rx) = mpsc::channel(64);
    let (stop, stopped) = oneshot::channel();
    StreamReporter {
        stop,
        tracker: tokio::spawn(track(Arc::downgrade(runtime), qconnect, tx, stopped)),
        sender: tokio::spawn(send(Arc::downgrade(runtime), rx)),
    }
}

/// The listen being reported: what its start was told, for its end.
struct Reported {
    track_id: u64,
    grant: StreamGrant,
    context_uuid: String,
}

async fn track(
    weak: Weak<AppRuntime<DaemonAdapter>>,
    qconnect: Arc<OnceLock<QconnectControl>>,
    tx: mpsc::Sender<Outgoing>,
    mut stopped: oneshot::Receiver<()>,
) {
    let mut tracker = ListenTracker::default();
    let mut reported: Option<Reported> = None;
    let mut tick = tokio::time::interval(SAMPLE_EVERY);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            _ = tick.tick() => {}
            _ = &mut stopped => {
                // Dropping `tx` on return is what tells the sender to flush.
                if let Some(edge) = tracker.finish(Instant::now()) {
                    report_end(&mut reported, edge, &tx);
                }
                return;
            }
        }
        let Some(rt) = weak.upgrade() else { return };
        let event = rt.core().player().get_playback_event();
        let sample = Sample {
            track_id: event.track_id,
            is_playing: event.is_playing,
            position_secs: event.position,
            duration_secs: event.duration,
        };
        for edge in tracker.observe(sample, Instant::now(), SystemTime::now()) {
            let ListenEdge::Started { track_id, at } = edge else {
                report_end(&mut reported, edge, &tx);
                continue;
            };
            reported = None;
            let client = rt.core().client().read().await.clone();
            let Some(grant) = client.and_then(|client| client.stream_grant(track_id)) else {
                log::info!(
                    "[PlayReport] Not reporting track {track_id}: this process fetched no stream for it"
                );
                continue;
            };
            if grant.sample {
                log::info!("[PlayReport] Not reporting track {track_id}: a preview");
                continue;
            }
            let context_uuid = match qconnect.get() {
                Some(control) => control.track_context_uuid(track_id).await,
                None => None,
            }
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
            queue(
                &tx,
                Outgoing::Start(StreamingStart {
                    track_id,
                    date: at
                        .duration_since(UNIX_EPOCH)
                        .map(|since| since.as_secs())
                        .unwrap_or(0),
                    format_id: grant.format_id,
                }),
            );
            reported = Some(Reported {
                track_id,
                grant,
                context_uuid,
            });
        }
    }
}

/// Queue the end report for a listen whose start was reported. A listen of
/// no measurable length is not a play, and is not reported.
fn report_end(reported: &mut Option<Reported>, edge: ListenEdge, tx: &mpsc::Sender<Outgoing>) {
    let ListenEdge::Ended {
        track_id,
        started,
        listened_secs,
    } = edge
    else {
        return;
    };
    let Some(listen) = reported.take().filter(|r| r.track_id == track_id) else {
        return;
    };
    let Some(blob) = listen.grant.blob else {
        log::info!(
            "[PlayReport] No end report for track {track_id}: its stream URL carried no blob"
        );
        return;
    };
    if listened_secs == 0 {
        return;
    }
    queue(
        tx,
        Outgoing::End(StreamingEnd {
            track_id,
            blob,
            track_context_uuid: listen.context_uuid,
            started,
            duration_secs: listened_secs,
        }),
    );
}

fn queue(tx: &mpsc::Sender<Outgoing>, report: Outgoing) {
    if let Err(err) = tx.try_send(report) {
        log::warn!("[PlayReport] Dropped a report, the sender is behind: {err}");
    }
}

/// Whether a failed report is worth holding for another try.
fn worth_retrying(err: &ApiError) -> bool {
    err.is_transient()
        || matches!(
            err,
            ApiError::ForbiddenCircuitOpen(_) | ApiError::AuthenticationError(_)
        )
}

fn hold(
    starts: &mut VecDeque<StreamingStart>,
    ends: &mut VecDeque<StreamingEnd>,
    report: Outgoing,
) {
    fn bounded<T>(pending: &mut VecDeque<T>, report: T) {
        if pending.len() >= MAX_PENDING {
            pending.pop_front();
            log::warn!("[PlayReport] Too many reports waiting for a retry; dropped the oldest");
        }
        pending.push_back(report);
    }
    match report {
        Outgoing::Start(start) => bounded(starts, start),
        Outgoing::End(end) => bounded(ends, end),
    }
}

/// What became of one batch.
enum Sent {
    Taken,
    /// Worth another try later; the batch stays held.
    Retry,
    /// Refused for good; the batch is dropped.
    Rejected,
}

fn outcome(kind: &str, result: Result<(), ApiError>) -> Sent {
    match result {
        Ok(()) => Sent::Taken,
        Err(err) if worth_retrying(&err) => {
            log::info!("[PlayReport] {kind} report failed, will retry: {err}");
            Sent::Retry
        }
        Err(err) => {
            log::warn!("[PlayReport] {kind} report rejected, dropping it: {err}");
            Sent::Rejected
        }
    }
}

/// Send what is held, a `BATCH` at a time, oldest first. Returns whether
/// anything is left for a retry.
async fn send_held(
    client: &qbz_qobuz::QobuzClient,
    starts: &mut VecDeque<StreamingStart>,
    ends: &mut VecDeque<StreamingEnd>,
) -> bool {
    while !starts.is_empty() {
        let batch: Vec<_> = starts.iter().take(BATCH).cloned().collect();
        match outcome("Start", client.report_streaming_start(&batch).await) {
            Sent::Taken => {
                let tracks: Vec<String> = batch
                    .iter()
                    .map(|s| format!("{} (format {})", s.track_id, s.format_id))
                    .collect();
                log::info!("[PlayReport] Reported the start of {}", tracks.join(", "));
            }
            Sent::Retry => break,
            Sent::Rejected => {}
        }
        starts.drain(..batch.len());
    }
    let software_version = format!("pibuz-{}", crate::VERSION);
    while !ends.is_empty() {
        let batch: Vec<_> = ends.iter().take(BATCH).cloned().collect();
        match outcome(
            "End",
            client.report_streaming_end(&batch, &software_version).await,
        ) {
            Sent::Taken => {
                let plays: Vec<String> = batch
                    .iter()
                    .map(|e| format!("{} ({} s)", e.track_id, e.duration_secs))
                    .collect();
                log::info!("[PlayReport] Reported the end of {}", plays.join(", "));
            }
            Sent::Retry => break,
            Sent::Rejected => {}
        }
        ends.drain(..batch.len());
    }
    !(starts.is_empty() && ends.is_empty())
}

async fn send(weak: Weak<AppRuntime<DaemonAdapter>>, mut rx: mpsc::Receiver<Outgoing>) {
    let mut starts: VecDeque<StreamingStart> = VecDeque::new();
    let mut ends: VecDeque<StreamingEnd> = VecDeque::new();
    let mut backoff: Option<Duration> = None;
    loop {
        let incoming = match backoff {
            Some(delay) => tokio::time::timeout(delay, rx.recv()).await.ok(),
            None => Some(rx.recv().await),
        };
        // The tracker hung up: shutdown. One last try at what is held.
        let closing = matches!(incoming, Some(None));
        if let Some(Some(report)) = incoming {
            hold(&mut starts, &mut ends, report);
        }
        while let Ok(report) = rx.try_recv() {
            hold(&mut starts, &mut ends, report);
        }
        if closing && starts.is_empty() && ends.is_empty() {
            return;
        }

        let client = match weak.upgrade() {
            Some(rt) => rt.core().client().read().await.clone(),
            None => return,
        };
        let failed = match client {
            Some(client) => send_held(&client, &mut starts, &mut ends).await,
            None => !(starts.is_empty() && ends.is_empty()),
        };
        if closing {
            return;
        }
        backoff = failed.then(|| {
            backoff
                .map(|delay| (delay * 2).min(MAX_RETRY))
                .unwrap_or(FIRST_RETRY)
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Drives a tracker on a synthetic clock, one sample per second.
    struct Clock {
        tracker: ListenTracker,
        start: Instant,
        secs: u64,
    }

    impl Clock {
        fn new() -> Self {
            Self {
                tracker: ListenTracker::default(),
                start: Instant::now(),
                secs: 0,
            }
        }

        fn wall(secs: u64) -> SystemTime {
            UNIX_EPOCH + Duration::from_secs(1_800_000_000 + secs)
        }

        /// `count` samples a second apart, the position advancing while
        /// playing. Returns every edge they produced.
        fn run(
            &mut self,
            count: u64,
            track_id: u64,
            playing: bool,
            position: &mut u64,
            duration: u64,
        ) -> Vec<ListenEdge> {
            let mut edges = Vec::new();
            for _ in 0..count {
                edges.extend(self.tracker.observe(
                    Sample {
                        track_id,
                        is_playing: playing,
                        position_secs: *position,
                        duration_secs: duration,
                    },
                    self.start + Duration::from_secs(self.secs),
                    Self::wall(self.secs),
                ));
                self.secs += 1;
                if playing {
                    *position += 1;
                }
            }
            edges
        }
    }

    #[test]
    fn a_track_played_through_to_the_next_is_one_listen_of_its_length() {
        let mut clock = Clock::new();
        let mut position = 0;
        let edges = clock.run(180, 1, true, &mut position, 180);
        assert_eq!(
            edges,
            vec![ListenEdge::Started {
                track_id: 1,
                at: Clock::wall(0)
            }]
        );
        let mut next = 0;
        let edges = clock.run(1, 2, true, &mut next, 200);
        assert_eq!(
            edges,
            vec![
                ListenEdge::Ended {
                    track_id: 1,
                    started: Clock::wall(0),
                    listened_secs: 180,
                },
                ListenEdge::Started {
                    track_id: 2,
                    at: Clock::wall(180)
                },
            ]
        );
    }

    #[test]
    fn a_pause_does_not_count_and_does_not_end_the_listen() {
        let mut clock = Clock::new();
        let mut position = 0;
        clock.run(30, 1, true, &mut position, 240);
        assert!(clock.run(120, 1, false, &mut position, 240).is_empty());
        assert!(clock.run(30, 1, true, &mut position, 240).is_empty());
        let mut next = 0;
        let edges = clock.run(1, 2, true, &mut next, 240);
        assert_eq!(
            edges[0],
            ListenEdge::Ended {
                track_id: 1,
                started: Clock::wall(0),
                listened_secs: 60,
            }
        );
    }

    #[test]
    fn a_long_pause_ends_the_listen_and_playing_on_is_a_new_one() {
        let mut clock = Clock::new();
        let mut position = 0;
        clock.run(45, 1, true, &mut position, 240);
        let edges = clock.run(
            PAUSE_ENDS_LISTEN.as_secs() + 1,
            1,
            false,
            &mut position,
            240,
        );
        assert_eq!(
            edges,
            vec![ListenEdge::Ended {
                track_id: 1,
                started: Clock::wall(0),
                listened_secs: 45,
            }]
        );
        let resumed_at = clock.secs;
        assert_eq!(
            clock.run(1, 1, true, &mut position, 240),
            vec![ListenEdge::Started {
                track_id: 1,
                at: Clock::wall(resumed_at)
            }]
        );
    }

    #[test]
    fn a_stop_that_clears_the_track_ends_the_listen_at_once() {
        let mut clock = Clock::new();
        let mut position = 0;
        clock.run(20, 1, true, &mut position, 240);
        let mut none = 0;
        assert_eq!(
            clock.run(1, 0, false, &mut none, 0),
            vec![ListenEdge::Ended {
                track_id: 1,
                started: Clock::wall(0),
                listened_secs: 20,
            }]
        );
    }

    #[test]
    fn repeat_one_starting_the_track_over_is_a_second_listen() {
        let mut clock = Clock::new();
        let mut position = 0;
        clock.run(60, 1, true, &mut position, 60);
        let mut again = 0;
        let edges = clock.run(1, 1, true, &mut again, 60);
        assert_eq!(
            edges,
            vec![
                ListenEdge::Ended {
                    track_id: 1,
                    started: Clock::wall(0),
                    listened_secs: 60,
                },
                ListenEdge::Started {
                    track_id: 1,
                    at: Clock::wall(60)
                },
            ]
        );
    }

    #[test]
    fn a_seek_back_to_the_start_is_not_a_new_listen() {
        let mut clock = Clock::new();
        let mut position = 0;
        clock.run(90, 1, true, &mut position, 240);
        let mut start = 0;
        assert!(clock.run(10, 1, true, &mut start, 240).is_empty());
    }

    #[test]
    fn nothing_is_heard_until_something_plays() {
        let mut clock = Clock::new();
        let mut position = 0;
        assert!(clock.run(5, 0, false, &mut position, 0).is_empty());
        assert!(
            clock.run(5, 1, false, &mut position, 240).is_empty(),
            "a track loaded and paused has not been listened to"
        );
    }

    #[test]
    fn a_seek_back_does_not_make_a_play_longer_than_its_track() {
        let mut clock = Clock::new();
        let mut position = 0;
        clock.run(50, 1, true, &mut position, 60);
        let mut back = 20;
        clock.run(40, 1, true, &mut back, 60);
        let mut next = 0;
        assert_eq!(
            clock.run(1, 2, true, &mut next, 200)[0],
            ListenEdge::Ended {
                track_id: 1,
                started: Clock::wall(0),
                listened_secs: 60,
            }
        );
    }

    #[test]
    fn shutdown_ends_the_listen_in_progress_with_the_time_since_the_last_sample() {
        let mut clock = Clock::new();
        let mut position = 0;
        clock.run(30, 1, true, &mut position, 240);
        // The 30th sample was at 29 s; shutdown comes at 31.5 s.
        let now = clock.start + Duration::from_millis(31_500);
        assert_eq!(
            clock.tracker.finish(now),
            Some(ListenEdge::Ended {
                track_id: 1,
                started: Clock::wall(0),
                listened_secs: 32,
            })
        );
        assert_eq!(clock.tracker.finish(now), None, "it ends once");
    }

    #[test]
    fn shutdown_while_paused_counts_none_of_the_pause() {
        let mut clock = Clock::new();
        let mut position = 0;
        clock.run(30, 1, true, &mut position, 240);
        clock.run(30, 1, false, &mut position, 240);
        let now = clock.start + Duration::from_secs(300);
        assert_eq!(
            clock.tracker.finish(now),
            Some(ListenEdge::Ended {
                track_id: 1,
                started: Clock::wall(0),
                listened_secs: 30,
            })
        );
    }
}
