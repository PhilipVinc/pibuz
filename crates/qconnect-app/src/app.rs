use std::{
    sync::{Arc, Mutex as StdMutex},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use qconnect_core::{
    apply_event, apply_renderer_command, PendingCorrelation, PendingQueueAction,
    QConnectQueueState, QConnectRendererState, QueueEvent, QueueItem, QueueVersion,
    RendererCommand,
};
use qconnect_protocol::{
    build_qconnect_outbound_envelope, build_qconnect_renderer_outbound_envelope,
    decode_playback_error, decode_server_errors, parse_inbound_event, InboundEnvelope,
    QueueCommand, QueueCommandType, QueueEventType, QueueServerEvent, RendererCommandType,
    RendererReport, RendererReportType, RendererServerCommand,
};
use qconnect_transport_ws::{TransportEvent, WsTransport, WsTransportConfig};
use serde_json::Value;
use tokio::sync::Mutex;
use uuid::Uuid;

use async_trait::async_trait;

use crate::session::{
    deferred_join_reason, is_local_renderer_active, is_peer_renderer_active,
    normalize_active_renderer_id, refresh_local_renderer_id, should_arm_renderer_watchdog,
    should_reask_queue_state, should_reclaim_render, LocalIdentity,
    QconnectFileAudioQualitySnapshot, QconnectLifecycleState, QconnectRendererInfo, RendererStatus,
    PLAYING_STATE_PLAYING, PLAYING_STATE_UNKNOWN, QCONNECT_RENDERER_LOST_TIMEOUT_MS,
};
use crate::{
    ensure_session_renderer_state, sync_session_renderer_active_flags, QconnectAppError,
    QconnectAppEvent, QconnectEventSink, QconnectRemoteSyncState, QconnectRuntimeState,
};

pub struct QconnectApp<TTransport, TSink>
where
    TTransport: WsTransport,
    TSink: QconnectEventSink,
{
    transport: Arc<TTransport>,
    sink: Arc<TSink>,
    state: Arc<Mutex<QconnectRuntimeState>>,
    /// Remote-sync accumulator (session topology, renderer-state cache,
    /// materialization cache, load-attempt dedup, watchdog epoch). Held behind
    /// its OWN Mutex, disjoint from `state`: the two are never co-locked, so the
    /// renderer-report hot path never serializes against session/watchdog work
    /// and there is no deadlock edge against `clear_pending_if_matches` (which
    /// locks `state`). The session loop and the renderer orchestration both lock
    /// THIS one — one Mutex, not two.
    sync: Arc<Mutex<QconnectRemoteSyncState>>,
    /// Paces the acknowledgements of a controller's volume commands; see
    /// [`VolumeAckThrottle`].
    volume_ack: Arc<StdMutex<VolumeAckThrottle>>,
    /// Paces `RNDR_SRVR_STATE_UPDATED`; see [`STATE_REPORT_INTERVAL`].
    state_report: Arc<StdMutex<StateReportPace>>,
}

/// How often a state report goes out.
///
/// While a track loads (about a second on a small board) the report loop's
/// ticks and the answers to the controller's SetStates queue up behind it and
/// then all leave in the same millisecond: 7 and 8 `STATE_UPDATED` at once,
/// measured on a Pi Zero 2 W during quick skips. The cloud took the first,
/// passed over the next nine and answered the tenth with
/// `Server error 1003: Message gap too large` — the same drop the volume
/// drag drew. So the first report goes at once and the rest at most once per
/// interval, always the latest one, the last included.
const STATE_REPORT_INTERVAL: Duration = Duration::from_millis(250);

#[derive(Debug)]
struct StateReportPace {
    throttle: VolumeAckThrottle,
    /// The newest report held back; the trailing flush sends it.
    pending: Option<RendererReport>,
}

/// How often a slider drag is acknowledged.
///
/// The controller sends a `SetVolume` per step of a drag — 45 of them in three
/// seconds, measured, some in the same millisecond — and each used to be
/// answered with its own `VOLUME_CHANGED`. Once, mid-drag, the cloud answered
/// `Server error 1003: Message gap too large` and dropped the connection for
/// eight seconds. So the first step is acknowledged at once, as before, and
/// the rest of the drag at most once per interval, always with the latest
/// level, the last one included.
const VOLUME_ACK_INTERVAL: Duration = Duration::from_millis(250);

#[derive(Debug)]
struct VolumeAckThrottle {
    interval: Duration,
    last_sent: Option<Instant>,
    /// A trailing ack is scheduled; it will carry whatever the level is then.
    flush_armed: bool,
}

#[derive(Debug, PartialEq, Eq)]
enum VolumeAck {
    Now,
    After(Duration),
    AlreadyScheduled,
}

impl VolumeAckThrottle {
    fn new(interval: Duration) -> Self {
        Self {
            interval,
            last_sent: None,
            flush_armed: false,
        }
    }

    fn on_command(&mut self, now: Instant) -> VolumeAck {
        if self.flush_armed {
            return VolumeAck::AlreadyScheduled;
        }
        match self.last_sent {
            Some(at) if now.duration_since(at) < self.interval => {
                self.flush_armed = true;
                VolumeAck::After(self.interval - now.duration_since(at))
            }
            _ => {
                self.last_sent = Some(now);
                VolumeAck::Now
            }
        }
    }

    fn on_flush(&mut self, now: Instant) {
        self.flush_armed = false;
        self.last_sent = Some(now);
    }
}

impl<TTransport, TSink> Clone for QconnectApp<TTransport, TSink>
where
    TTransport: WsTransport,
    TSink: QconnectEventSink,
{
    fn clone(&self) -> Self {
        Self {
            transport: Arc::clone(&self.transport),
            sink: Arc::clone(&self.sink),
            state: Arc::clone(&self.state),
            sync: Arc::clone(&self.sync),
            volume_ack: Arc::clone(&self.volume_ack),
            state_report: Arc::clone(&self.state_report),
        }
    }
}

impl<TTransport, TSink> QconnectApp<TTransport, TSink>
where
    TTransport: WsTransport + 'static,
    TSink: QconnectEventSink + 'static,
{
    const PENDING_ACTION_TIMEOUT_MS: u64 = 10_000;

    /// Construct the app. `sync` is the shared remote-sync accumulator handle:
    /// the host builds it, hands a clone to its event sink / service loop, and
    /// passes the SAME `Arc` here so there is exactly one lock backing the
    /// session/liveness/renderer paths.
    pub fn new(
        transport: Arc<TTransport>,
        sink: Arc<TSink>,
        sync: Arc<Mutex<QconnectRemoteSyncState>>,
    ) -> Self {
        Self {
            transport,
            sink,
            state: Arc::new(Mutex::new(QconnectRuntimeState::default())),
            sync,
            volume_ack: Arc::new(StdMutex::new(VolumeAckThrottle::new(VOLUME_ACK_INTERVAL))),
            state_report: Arc::new(StdMutex::new(StateReportPace {
                throttle: VolumeAckThrottle::new(STATE_REPORT_INTERVAL),
                pending: None,
            })),
        }
    }

    /// Pace state reports at `interval` instead of [`STATE_REPORT_INTERVAL`];
    /// zero sends every one at once. For the controller harness.
    #[cfg(test)]
    pub(crate) fn set_state_report_interval(&self, interval: Duration) {
        if let Ok(mut pace) = self.state_report.lock() {
            pace.throttle.interval = interval;
        }
    }

    /// Pace volume acks at `interval` instead of [`VOLUME_ACK_INTERVAL`]; zero
    /// acknowledges every command at once. For the controller harness, whose
    /// cases run in microseconds.
    #[cfg(test)]
    pub(crate) fn set_volume_ack_interval(&self, interval: Duration) {
        if let Ok(mut throttle) = self.volume_ack.lock() {
            throttle.interval = interval;
        }
    }

    #[cfg(test)]
    pub(crate) fn state_handle(&self) -> Arc<Mutex<QconnectRuntimeState>> {
        Arc::clone(&self.state)
    }

    /// Shared handle to the remote-sync accumulator. The host uses this so its
    /// event sink, service loop, and renderer engine lock the very same Mutex
    /// the app's own session/watchdog methods lock.
    pub(crate) fn sync_handle(&self) -> Arc<Mutex<QconnectRemoteSyncState>> {
        Arc::clone(&self.sync)
    }

    pub fn subscribe_transport_events(&self) -> tokio::sync::broadcast::Receiver<TransportEvent> {
        self.transport.subscribe()
    }

    pub async fn connect(&self, config: WsTransportConfig) -> Result<(), QconnectAppError> {
        self.transport.connect(config).await?;
        {
            let mut state = self.state.lock().await;
            state.transport_connected = true;
        }
        self.sink
            .on_event(QconnectAppEvent::TransportConnected)
            .await;
        Ok(())
    }

    pub async fn disconnect(&self) -> Result<(), QconnectAppError> {
        self.transport.disconnect().await?;
        {
            let mut state = self.state.lock().await;
            state.transport_connected = false;
            state.pending.clear();
        }
        self.sink
            .on_event(QconnectAppEvent::TransportDisconnected)
            .await;
        Ok(())
    }

    pub async fn queue_state_snapshot(&self) -> QConnectQueueState {
        self.state.lock().await.queue.clone()
    }

    pub async fn renderer_state_snapshot(&self) -> QConnectRendererState {
        self.state.lock().await.renderer.clone()
    }

    pub async fn build_queue_command(
        &self,
        command_type: QueueCommandType,
        payload: Value,
    ) -> QueueCommand {
        let version_ref = self.state.lock().await.queue.version;
        QueueCommand::new(command_type, self.next_action_uuid(), version_ref, payload)
    }

    pub async fn send_queue_command(
        &self,
        command: QueueCommand,
    ) -> Result<String, QconnectAppError> {
        let action_uuid = command.action_uuid.clone();
        let is_set_active_renderer_action = matches!(
            command.command_type,
            QueueCommandType::CtrlSrvrSetActiveRenderer
        );
        let pending = PendingQueueAction {
            uuid: action_uuid.clone(),
            queue_version_ref: command.queue_version_ref,
            emit_result_event: true,
            is_ask_for_state_action: matches!(
                command.command_type,
                QueueCommandType::CtrlSrvrAskForQueueState
            ),
            is_transport_control_action: matches!(
                command.command_type,
                QueueCommandType::CtrlSrvrSetPlayerState
            ),
            is_set_loop_mode_action: matches!(
                command.command_type,
                QueueCommandType::CtrlSrvrSetLoopMode
            ),
            is_set_volume_action: matches!(
                command.command_type,
                QueueCommandType::CtrlSrvrSetVolume
            ),
            is_set_active_renderer_action,
            expected_active_renderer_id: if is_set_active_renderer_action {
                pending_active_renderer_id_from_payload(&command.payload)
            } else {
                None
            },
            concurrency_error: false,
            sent_at_ms: now_ms(),
        };

        {
            let mut state = self.state.lock().await;
            state.pending.start(pending)?;
        }

        let envelope = build_qconnect_outbound_envelope(command)?;
        if let Err(err) = self.transport.send(envelope).await {
            let mut state = self.state.lock().await;
            state.pending.clear();
            return Err(err.into());
        }

        self.sink
            .on_event(QconnectAppEvent::PendingActionStarted {
                uuid: action_uuid.clone(),
            })
            .await;
        self.spawn_pending_timeout_watch(action_uuid.clone());
        Ok(action_uuid)
    }

    pub async fn send_renderer_report_command(
        &self,
        report: RendererReport,
    ) -> Result<(), QconnectAppError> {
        self.send_renderer_report(report).await
    }

    /// Emit a RndrSrvrFileAudioQualityChanged report describing the decoded file
    /// format, deduped against the last reported value. Returns Ok(true) when a
    /// report was sent. The host's report loop feeds this; the snapshot is
    /// produced from the engine's `current_output_format()`.
    pub async fn report_file_audio_quality_if_changed(
        &self,
        queue_version: QueueVersion,
        audio_quality: QconnectFileAudioQualitySnapshot,
    ) -> Result<bool, String> {
        let sync_state = self.sync_handle();
        {
            let state = sync_state.lock().await;
            if state.last_reported_file_audio_quality == Some(audio_quality) {
                return Ok(false);
            }
        }

        let report = RendererReport::new(
            RendererReportType::RndrSrvrFileAudioQualityChanged,
            Uuid::new_v4().to_string(),
            queue_version,
            serde_json::json!({
                "sampling_rate": audio_quality.sampling_rate,
                "bit_depth": audio_quality.bit_depth,
                "nb_channels": audio_quality.nb_channels,
                "audio_quality": audio_quality.audio_quality
            }),
        );

        self.send_renderer_report_command(report)
            .await
            .map_err(|err| format!("send file audio quality report failed: {err}"))?;

        let mut state = sync_state.lock().await;
        state.last_reported_file_audio_quality = Some(audio_quality);
        Ok(true)
    }

    /// Emit a RndrSrvrDeviceAudioQualityChanged(27) report describing the actual
    /// DAC output format (sampling_rate / bit_depth / nb_channels), deduped against
    /// the last reported value. Returns Ok(true) when a report was sent.
    pub async fn report_device_audio_quality_if_changed(
        &self,
        queue_version: QueueVersion,
        sampling_rate: i32,
        bit_depth: i32,
        nb_channels: i32,
    ) -> Result<bool, String> {
        let sync_state = self.sync_handle();
        let key = (sampling_rate, bit_depth, nb_channels);
        {
            let state = sync_state.lock().await;
            if state.last_reported_device_audio_quality == Some(key) {
                return Ok(false);
            }
        }

        let report = RendererReport::new(
            RendererReportType::RndrSrvrDeviceAudioQualityChanged,
            Uuid::new_v4().to_string(),
            queue_version,
            serde_json::json!({
                "sampling_rate": sampling_rate,
                "bit_depth": bit_depth,
                "nb_channels": nb_channels
            }),
        );

        self.send_renderer_report_command(report)
            .await
            .map_err(|err| format!("send device audio quality report failed: {err}"))?;

        let mut state = sync_state.lock().await;
        state.last_reported_device_audio_quality = Some(key);
        Ok(true)
    }

    /// Update the renderer state's position from the engine's playback position.
    /// This keeps the internal state in sync with the actual audio playback, so that
    /// renderer reports triggered by server commands (pause/resume) include the real position.
    pub async fn update_renderer_position(&self, position_ms: u64) {
        let mut state = self.state.lock().await;
        state.renderer.current_position_ms = Some(position_ms);
    }

    /// Publish the duration of the track this renderer is on, so the SetState
    /// echo can state one. Without it that echo reports `duration: null`, which
    /// controllers read as "blank the progress display": every play/pause wiped
    /// the elapsed time and total length until the renderer's own report loop
    /// came round again.
    pub async fn update_renderer_duration(&self, duration_ms: u64) {
        let mut state = self.state.lock().await;
        state.renderer.current_duration_ms = Some(duration_ms);
    }

    /// Publish a track this renderer moved to on its own, with nothing
    /// loaded — a played-out queue coming to rest on its first track. The
    /// cached current track otherwise only follows the cloud's commands, so
    /// a later state-only play would cold-load the track that just ended
    /// rather than the one the controller is now showing.
    pub async fn update_renderer_current_track(&self, item: QueueItem) {
        let mut state = self.state.lock().await;
        state.renderer.current_track = Some(item);
    }

    pub(crate) async fn handle_transport_event(
        &self,
        event: TransportEvent,
    ) -> Result<(), QconnectAppError> {
        match event {
            TransportEvent::Connected => {
                {
                    let mut state = self.state.lock().await;
                    state.transport_connected = true;
                }
                self.sink
                    .on_event(QconnectAppEvent::TransportConnected)
                    .await;
            }
            TransportEvent::Disconnected => {
                {
                    let mut state = self.state.lock().await;
                    state.transport_connected = false;
                    state.pending.clear();
                }
                self.sink
                    .on_event(QconnectAppEvent::TransportDisconnected)
                    .await;
            }
            TransportEvent::InboundReceived(inbound) => {
                self.handle_inbound_envelope(inbound).await?;
            }
            TransportEvent::InboundQueueServerEvent(event) => {
                self.apply_server_event(event).await?;
            }
            TransportEvent::InboundRendererServerCommand(command) => {
                self.apply_renderer_server_command(command).await?;
            }
            TransportEvent::InboundPayloadBytes { payload, .. } => {
                // The batch carries renderer per-track failures as a tag-3
                // playback_error on a messages[] entry. The queue/renderer
                // decoders ignore it, so decode it here off the raw batch bytes.
                if let Some(error) = decode_playback_error(&payload) {
                    self.sink
                        .on_event(QconnectAppEvent::PlaybackError {
                            queue_item_id: error.queue_item_id,
                            error_type: error.error_type,
                            queue_version: error.queue_version,
                        })
                        .await;
                }
                // Session-level errors ride the same way, at tag 2.
                for error in decode_server_errors(&payload) {
                    self.sink
                        .on_event(QconnectAppEvent::ServerError {
                            code: error.code,
                            message: error.message,
                        })
                        .await;
                }
            }
            TransportEvent::Authenticated
            | TransportEvent::Subscribed
            | TransportEvent::SessionEstablished
            | TransportEvent::MaxReconnectAttemptsExceeded { .. }
            | TransportEvent::ReconnectScheduled { .. }
            | TransportEvent::KeepalivePingSent
            | TransportEvent::KeepalivePongReceived
            | TransportEvent::TransportError { .. }
            | TransportEvent::CloudError { .. }
            | TransportEvent::InboundFrameDecoded { .. }
            | TransportEvent::OutboundSent { .. } => {}
        }
        Ok(())
    }

    pub(crate) async fn handle_inbound_envelope(
        &self,
        inbound: InboundEnvelope,
    ) -> Result<(), QconnectAppError> {
        let event = parse_inbound_event(inbound)?;
        self.apply_server_event(event).await
    }

    async fn apply_server_event(&self, event: QueueServerEvent) -> Result<(), QconnectAppError> {
        // Session management events bypass the queue reducer entirely.
        // They provide session topology info (renderers, active renderer, etc.)
        if event.event_type.is_session_management() {
            let completed_uuid = {
                let mut state = self.state.lock().await;
                let matched_by_uuid = matches!(
                    state.pending.correlate(event.action_uuid.as_deref()),
                    PendingCorrelation::Matched
                );
                let matched_by_session_effect = state
                    .pending
                    .current()
                    .map(|pending| {
                        session_management_event_completes_pending_action(
                            pending,
                            &event.event_type,
                            &event.payload,
                        )
                    })
                    .unwrap_or(false);
                if matched_by_uuid || matched_by_session_effect {
                    state.pending.clear().map(|pending| pending.uuid)
                } else {
                    None
                }
            };

            if let Some(uuid) = completed_uuid {
                self.sink
                    .on_event(QconnectAppEvent::PendingActionCompleted { uuid })
                    .await;
            }

            self.sink
                .on_event(QconnectAppEvent::SessionManagementEvent {
                    message_type: event.message_type().to_string(),
                    payload: event.payload.clone(),
                })
                .await;
            return Ok(());
        }

        let mut completed_uuid: Option<String> = None;
        let mut canceled_uuid: Option<String> = None;
        let mut ignored_queue_error_uuid: Option<String> = None;
        let mut should_trigger_resync = false;
        let mut should_emit_queue_update = false;
        let remote_action_uuid = event.action_uuid.clone().unwrap_or_default();
        let snapshot: QConnectQueueState;

        {
            let mut state = self.state.lock().await;
            match state.pending.correlate(event.action_uuid.as_deref()) {
                PendingCorrelation::Matched => {
                    completed_uuid = state.pending.clear().map(|pending| pending.uuid);
                }
                PendingCorrelation::Concurrent => {
                    state.pending.mark_concurrency_error();
                    canceled_uuid = state.pending.clear().map(|pending| pending.uuid);
                    state.concurrency_canceled_action_uuid = canceled_uuid.clone();
                    should_trigger_resync = canceled_uuid.is_some();
                }
                PendingCorrelation::NoPending | PendingCorrelation::EventWithoutActionUuid => {}
            }

            let ignore_queue_error =
                matches!(event.event_type, QueueEventType::SrvrCtrlQueueErrorMessage)
                    && event.action_uuid.is_some()
                    && state.concurrency_canceled_action_uuid.as_deref()
                        == event.action_uuid.as_deref();

            if ignore_queue_error {
                ignored_queue_error_uuid = event.action_uuid.clone();
                state.concurrency_canceled_action_uuid = None;
            } else {
                let queue_event = map_server_event(&event, &state.queue);
                apply_event(&mut state.queue, &queue_event, now_ms());
                should_emit_queue_update = true;
                if matches!(
                    event.event_type,
                    QueueEventType::SrvrCtrlShuffleModeSet
                        | QueueEventType::SrvrCtrlQueueTracksReordered
                        | QueueEventType::SrvrCtrlQueueTracksRemoved
                        | QueueEventType::SrvrCtrlQueueTracksAddedFromAutoplay
                ) {
                    should_trigger_resync = true;
                }

                // queue_hash divergence seam. Inert today (local hash algorithm
                // is a BLOCKING unknown -> compute_local_queue_hash returns None),
                // so this never fires spurious resyncs. When the algorithm lands,
                // a mismatch will pull the authoritative QueueState.
                if queue_hashes_diverge(&state.queue) {
                    should_trigger_resync = true;
                }
            }
            snapshot = state.queue.clone();
        }

        if let Some(uuid) = completed_uuid {
            self.sink
                .on_event(QconnectAppEvent::PendingActionCompleted { uuid })
                .await;
        }

        if let Some(pending_uuid) = canceled_uuid {
            self.sink
                .on_event(
                    QconnectAppEvent::PendingActionCanceledByConcurrentRemoteEvent {
                        pending_uuid,
                        remote_action_uuid,
                    },
                )
                .await;
        }

        if let Some(action_uuid) = ignored_queue_error_uuid {
            self.sink
                .on_event(QconnectAppEvent::QueueErrorIgnoredByConcurrency { action_uuid })
                .await;
        }

        if should_emit_queue_update {
            self.sink
                .on_event(QconnectAppEvent::QueueUpdated(snapshot))
                .await;
        }

        if should_trigger_resync {
            self.trigger_queue_state_resync().await;
        }
        Ok(())
    }

    async fn apply_renderer_server_command(
        &self,
        command: RendererServerCommand,
    ) -> Result<(), QconnectAppError> {
        let Some(renderer_command) = map_renderer_server_command(&command) else {
            return Ok(());
        };

        // Detect echo SET_STATE commands: the server echoes every state report
        // as a SET_STATE with only next_track (playing_state=None,
        // current_track=None, current_position_ms=None). These echoes must
        // NOT trigger engine actions (align cursor, load track,
        // resume/pause) or state reports, otherwise they destroy the local
        // queue and cause feedback loops.
        //
        // Issue #387: a peer controller (e.g. official Qobuz mobile app)
        // sends a SEEK as SET_STATE with only current_position_ms set
        // (playing_state=None, current_track=None). The previous filter
        // matched that shape and silently swallowed the command, so the
        // renderer never moved its audio thread when an external controller
        // seeked.
        // Treat current_position_ms.is_some() as the signal that the
        // command carries real intent and must be propagated.
        let is_echo = matches!(
            &renderer_command,
            RendererCommand::SetState {
                playing_state,
                current_track,
                current_position_ms,
                ..
            } if playing_state.is_none()
                && current_track.is_none()
                && current_position_ms.is_none()
        );

        let (snapshot, queue_version) = {
            let mut state = self.state.lock().await;
            apply_renderer_command(&mut state.renderer, &renderer_command, now_ms());
            (state.renderer.clone(), state.queue.version)
        };

        // The session's loop mode is this one now. Record it BEFORE the sink
        // applies it to the engine: the host publishes local repeat changes by
        // comparing against `session_loop_mode`, and a stale value there would
        // send the session's own change straight back to it.
        if let RendererCommand::SetLoopMode { loop_mode } = renderer_command {
            self.sync.lock().await.session_loop_mode = Some(loop_mode);
        }

        // The controller that sent a level or a mute is showing it. Record that
        // as the cloud's view of us now, not when its echo lands — ~30 ms
        // later, and mid-drag several steps behind. A host that publishes
        // changes made on its own side compares against this view, and with it
        // lagging every step of a drag looked like a local change and went out
        // a second time.
        let echoed = match &renderer_command {
            RendererCommand::SetVolume { .. } => snapshot.volume.map(|level| (Some(level), None)),
            RendererCommand::MuteVolume { value } => Some((None, Some(*value))),
            _ => None,
        };
        if let Some((level, muted)) = echoed {
            let mut sync = self.sync.lock().await;
            if let Some(local_id) = sync.session.local_renderer_id {
                let view = ensure_session_renderer_state(&mut sync, local_id);
                if level.is_some() {
                    view.volume = level;
                }
                if muted.is_some() {
                    view.muted = muted;
                }
            }
        }

        // Always update renderer state (for tracking next_track etc.)
        self.sink
            .on_event(QconnectAppEvent::RendererUpdated(snapshot.clone()))
            .await;

        if is_echo {
            log::debug!("[QConnect] Skipping echo SET_STATE (no playing_state or current_track)");
            return Ok(());
        }

        self.sink
            .on_event(QconnectAppEvent::RendererCommandApplied {
                command: renderer_command.clone(),
                state: snapshot.clone(),
            })
            .await;

        self.send_renderer_reports(&renderer_command, &snapshot, queue_version)
            .await?;
        Ok(())
    }

    fn spawn_pending_timeout_watch(&self, action_uuid: String) {
        let app = self.clone();
        tokio::spawn(async move {
            app.watch_pending_action_timeout(action_uuid).await;
        });
    }

    async fn watch_pending_action_timeout(&self, action_uuid: String) {
        tokio::time::sleep(Duration::from_millis(Self::PENDING_ACTION_TIMEOUT_MS)).await;

        let (timed_out, timed_out_ask_for_state) = {
            let mut state = self.state.lock().await;
            let (is_same_pending, is_ask_for_state_action) = state
                .pending
                .current()
                .map(|pending| {
                    (
                        pending.uuid.as_str() == action_uuid,
                        pending.is_ask_for_state_action,
                    )
                })
                .unwrap_or((false, false));
            if is_same_pending {
                state.pending.clear();
                (true, is_ask_for_state_action)
            } else {
                (false, false)
            }
        };

        if !timed_out {
            return;
        }

        self.sink
            .on_event(QconnectAppEvent::PendingActionTimedOut {
                uuid: action_uuid,
                timeout_ms: Self::PENDING_ACTION_TIMEOUT_MS,
            })
            .await;

        if !timed_out_ask_for_state {
            self.trigger_queue_state_resync().await;
        }
    }

    async fn trigger_queue_state_resync(&self) {
        let queue_version_ref = {
            let state = self.state.lock().await;
            if state.pending.current().is_some() {
                return;
            }
            state.queue.version
        };

        let command = QueueCommand::new(
            QueueCommandType::CtrlSrvrAskForQueueState,
            self.next_action_uuid(),
            queue_version_ref,
            Value::Object(Default::default()),
        );

        if self.send_queue_command(command).await.is_ok() {
            self.sink
                .on_event(QconnectAppEvent::QueueResyncTriggered)
                .await;
        }
    }

    fn next_action_uuid(&self) -> String {
        Uuid::new_v4().to_string()
    }

    async fn send_renderer_reports(
        &self,
        command: &RendererCommand,
        renderer: &QConnectRendererState,
        queue_version_ref: qconnect_core::QueueVersion,
    ) -> Result<(), QconnectAppError> {
        match command {
            RendererCommand::SetState {
                playing_state,
                current_track,
                ..
            } => {
                // Only send a state report when the SET_STATE carries a meaningful
                // change (playing_state or current_track). The server echoes every
                // state report as a SET_STATE with only next_track updated, which
                // would create an infinite feedback loop if we replied to it.
                let is_substantive = playing_state.is_some() || current_track.is_some();
                if is_substantive {
                    let (current_queue_item_id, next_queue_item_id, answer_track_id) = {
                        let state = self.state.lock().await;
                        let (current, next, track_id) = setstate_report_queue_items(
                            current_track.as_ref(),
                            renderer,
                            &state.queue,
                            state.reported_queue_items,
                        );
                        // A track the command named is the cloud's own word,
                        // whatever the queue we hold says yet — it can arrive
                        // ahead of the queue. Otherwise an empty queue names
                        // none, and says so.
                        let (current, next) = if current_track.is_some() {
                            (current.map(|id| id as i64), next.map(|id| id as i64))
                        } else {
                            crate::queue_resolution::reported_queue_item_ids(
                                &state.queue,
                                current,
                                next,
                            )
                        };
                        (current, next, track_id)
                    };
                    // The length of the track this answer names. For a SetState
                    // naming a track that is the catalog's: the renderer's own
                    // figure is the track it was playing until a moment ago —
                    // on a skip, the previous one, and this answer lands after
                    // the report that had it right (issue #5). For a state-only
                    // one the renderer's figure comes first: its report loop
                    // publishes the audible track's, a 30 s preview's included.
                    // Separate lock from `state`: the two are never co-locked.
                    let catalog_length_ms = match answer_track_id {
                        Some(track_id) => self
                            .sync
                            .lock()
                            .await
                            .known_tracks
                            .get(&track_id)
                            .and_then(Option::as_ref)
                            .map(|track| track.duration_secs * 1000)
                            .filter(|&ms| ms > 0),
                        None => None,
                    };
                    let duration_ms = if current_track.is_some() {
                        catalog_length_ms.or(renderer.current_duration_ms)
                    } else {
                        renderer.current_duration_ms.or(catalog_length_ms)
                    };
                    log::info!(
                        // What the answer NAMES, not the cached renderer state:
                        // after a clear the cache still held the cleared tracks,
                        // and logging it hid what was really sent (issue #20).
                        "[QConnect/Report] SetState report: playing={:?} pos={:?} track={:?} item={:?} next_item={:?} qv={}.{}",
                        renderer.playing_state,
                        renderer.current_position_ms,
                        answer_track_id,
                        current_queue_item_id,
                        next_queue_item_id,
                        queue_version_ref.major,
                        queue_version_ref.minor
                    );
                    let report = RendererReport::new(
                        RendererReportType::RndrSrvrStateUpdated,
                        self.next_action_uuid(),
                        queue_version_ref,
                        serde_json::json!({
                            "playing_state": renderer.playing_state,
                            // No buffer state: this handler cannot know one. It
                            // runs immediately AFTER the command was applied —
                            // i.e. right after a load opened its stream — and it
                            // used to infer OK from "we have a playing_state",
                            // which announced "done buffering" while the buffer
                            // was in fact still filling. Milliseconds after the
                            // renderer raised BUFFERING, this overwrote it with
                            // OK, so the controller's loading spinner blinked out
                            // and only came back on the next report tick. Omitted
                            // (like `duration` below) it leaves the field alone,
                            // and the report loop — the only place that watches
                            // the buffer — stays authoritative.
                            "buffer_state": Option::<i32>::None,
                            "current_position": renderer.current_position_ms,
                            // The renderer publishes this (update_renderer_duration).
                            // It used to be a hardcoded None, and controllers treat a
                            // null duration as "blank the progress display" — so every
                            // play/pause flicked the elapsed time and total length to
                            // 0:00 until the next report from the renderer's own loop.
                            // Racing that echo with a faster follow-up only shortened
                            // the flash; stating the duration removes it.
                            "duration": duration_ms,
                            "queue_version": {
                                "major": queue_version_ref.major,
                                "minor": queue_version_ref.minor
                            },
                            // Stated, never left out: the wire drops a field at
                            // its default, so a missing item IS item 0 — the
                            // head of the queue. Leaving these out sent the
                            // phone back to the first track picked after every
                            // skip and pause (issue #5).
                            "current_queue_item_id": current_queue_item_id,
                            "next_queue_item_id": next_queue_item_id
                        }),
                    );
                    self.send_renderer_report(report).await?;
                } else {
                    log::debug!(
                        "[QConnect/Report] Skipping echo SET_STATE report (no playing_state or current_track change)"
                    );
                }
            }
            RendererCommand::SetVolume { volume, .. } => {
                let resolved_volume = renderer.volume.or(*volume);
                if let Some(resolved_volume) = resolved_volume {
                    let ack = self
                        .volume_ack
                        .lock()
                        .map(|mut throttle| throttle.on_command(Instant::now()))
                        .unwrap_or(VolumeAck::Now);
                    match ack {
                        VolumeAck::Now => {
                            self.send_volume_ack(resolved_volume, queue_version_ref)
                                .await?
                        }
                        VolumeAck::After(delay) => self.spawn_volume_ack_flush(delay),
                        VolumeAck::AlreadyScheduled => {}
                    }
                }
            }
            RendererCommand::MuteVolume { value } => {
                let report = RendererReport::new(
                    RendererReportType::RndrSrvrVolumeMuted,
                    self.next_action_uuid(),
                    queue_version_ref,
                    serde_json::json!({
                        "value": value
                    }),
                );
                self.send_renderer_report(report).await?;
            }
            RendererCommand::SetMaxAudioQuality { max_audio_quality } => {
                let report = RendererReport::new(
                    RendererReportType::RndrSrvrMaxAudioQualityChanged,
                    self.next_action_uuid(),
                    queue_version_ref,
                    serde_json::json!({
                        "max_audio_quality": max_audio_quality
                    }),
                );
                self.send_renderer_report(report).await?;
            }
            RendererCommand::SetActive { .. }
            | RendererCommand::SetLoopMode { .. }
            | RendererCommand::SetShuffleMode { .. } => {}
        }

        Ok(())
    }

    async fn send_volume_ack(
        &self,
        volume: i32,
        queue_version_ref: qconnect_core::QueueVersion,
    ) -> Result<(), QconnectAppError> {
        let report = RendererReport::new(
            RendererReportType::RndrSrvrVolumeChanged,
            self.next_action_uuid(),
            queue_version_ref,
            serde_json::json!({ "volume": volume }),
        );
        self.send_renderer_report(report).await
    }

    /// The trailing ack of a drag: the level as it stands when it fires.
    /// Bounded like `spawn_pending_timeout_watch`, a fraction of a second.
    fn spawn_volume_ack_flush(&self, delay: Duration) {
        let app = self.clone();
        tokio::spawn(async move {
            tokio::time::sleep(delay).await;
            if let Ok(mut throttle) = app.volume_ack.lock() {
                throttle.on_flush(Instant::now());
            }
            let (volume, version) = {
                let state = app.state.lock().await;
                (state.renderer.volume, state.queue.version)
            };
            if let Some(volume) = volume {
                if let Err(err) = app.send_volume_ack(volume, version).await {
                    log::warn!("[QConnect] Failed to acknowledge the volume: {err}");
                }
            }
        });
    }

    /// Every renderer report goes out through here, the host's own report loop
    /// included, so this is where we learn which queue item the controller is
    /// showing for us: the one our last state report named.
    ///
    /// That is the answer a state-only SetState (a pause, a play) has to repeat.
    /// The cached `current_track` cannot give it: it follows the cloud's
    /// commands, so after a gapless advance it still names the track the cloud
    /// last ordered. The report loop names the AUDIBLE track.
    async fn send_renderer_report(&self, report: RendererReport) -> Result<(), QconnectAppError> {
        if report.message_type() != "MESSAGE_TYPE_RNDR_SRVR_STATE_UPDATED" {
            return self.send_renderer_report_now(report).await;
        }
        // Paced: see `STATE_REPORT_INTERVAL`. A report held back replaces the
        // one held before it, so the flush always carries the latest state.
        let (send_now, flush_after) = match self.state_report.lock() {
            Ok(mut pace) => match pace.throttle.on_command(Instant::now()) {
                VolumeAck::Now => {
                    pace.pending = None;
                    (Some(report), None)
                }
                VolumeAck::After(delay) => {
                    pace.pending = Some(report);
                    (None, Some(delay))
                }
                VolumeAck::AlreadyScheduled => {
                    pace.pending = Some(report);
                    (None, None)
                }
            },
            Err(_) => (Some(report), None),
        };
        if let Some(delay) = flush_after {
            self.spawn_state_report_flush(delay);
        }
        match send_now {
            Some(report) => self.send_renderer_report_now(report).await,
            None => Ok(()),
        }
    }

    /// The trailing report of a burst: the newest one held back.
    fn spawn_state_report_flush(&self, delay: Duration) {
        let app = self.clone();
        tokio::spawn(async move {
            tokio::time::sleep(delay).await;
            let pending = match app.state_report.lock() {
                Ok(mut pace) => {
                    pace.throttle.on_flush(Instant::now());
                    pace.pending.take()
                }
                Err(_) => None,
            };
            if let Some(report) = pending {
                if let Err(err) = app.send_renderer_report_now(report).await {
                    log::warn!("[QConnect] Failed to send the held-back state report: {err}");
                }
            }
        });
    }

    async fn send_renderer_report_now(
        &self,
        report: RendererReport,
    ) -> Result<(), QconnectAppError> {
        // What this report names, for the next state-only answer: an item, or
        // — stated as `NO_QUEUE_ITEM` — none, which forgets the last one named.
        // A report that leaves the item out changes nothing.
        let reported = (report.message_type() == "MESSAGE_TYPE_RNDR_SRVR_STATE_UPDATED")
            .then(|| {
                let current = report.payload.get("current_queue_item_id")?.as_i64()?;
                if current == crate::queue_resolution::NO_QUEUE_ITEM {
                    return Some(None);
                }
                let next = report
                    .payload
                    .get("next_queue_item_id")
                    .and_then(Value::as_u64);
                Some(Some((u64::try_from(current).ok()?, next)))
            })
            .flatten();
        let envelope = build_qconnect_renderer_outbound_envelope(report)?;
        self.transport.send(envelope).await?;
        if let Some(reported) = reported {
            self.state.lock().await.reported_queue_items = reported;
        }
        Ok(())
    }
}

/// The `(current, next)` queue items a SetState's answer names, and the track
/// the current one holds.
///
/// - The command named a track: that one, normalized the way every report
///   names it (a fresh release's placeholder head is item 0), and the next
///   track the command named with it.
/// - A state-only command (pause, play): what our last state report named,
///   while the queue still holds it — the screen already shows it, and it
///   follows the audible track through gapless advances that no command named.
/// - Otherwise the cached current track, the last thing the cloud ordered —
///   unless the queue is empty. A cleared queue holds no items to name, and
///   naming the cached ones anyway drew "Current track not found in queue nor
///   autoplay" from the cloud (issue #20): the cache keeps them because the
///   cloud marks "no track" with a sentinel the decoder reads as "unchanged".
///   `None` here is not yet what goes on the wire: the caller states it as the
///   cloud's own `-1` (`queue_resolution::reported_queue_item_ids`), because
///   left out it reads as item 0, which an empty queue does not hold either.
fn setstate_report_queue_items(
    named: Option<&QueueItem>,
    renderer: &QConnectRendererState,
    queue: &QConnectQueueState,
    reported: Option<(u64, Option<u64>)>,
) -> (Option<u64>, Option<u64>, Option<u64>) {
    use crate::queue_resolution::{
        find_cursor_index_by_queue_item_id, normalize_current_queue_item_id_from_queue_state,
        ordered_queue_cursors, QconnectOrderedQueueCursor,
    };

    let normalized = |item: &QueueItem| {
        queue
            .queue_items
            .iter()
            .position(|queued| {
                queued.queue_item_id == item.queue_item_id && queued.track_id == item.track_id
            })
            .map(|index| normalize_current_queue_item_id_from_queue_state(queue, index))
            .unwrap_or(item.queue_item_id)
    };
    let next = || renderer.next_track.as_ref().map(|item| item.queue_item_id);

    if let Some(item) = named {
        return (Some(normalized(item)), next(), Some(item.track_id));
    }
    if let Some((current, reported_next)) = reported {
        let cursors = ordered_queue_cursors(queue);
        if let Some(cursor) = find_cursor_index_by_queue_item_id(&cursors, queue, Some(current))
            .map(|position| cursors[position])
        {
            let track_id = match cursor {
                QconnectOrderedQueueCursor::Queue(index) => queue.queue_items[index].track_id,
                QconnectOrderedQueueCursor::Autoplay(index) => queue.autoplay_items[index].track_id,
            };
            return (Some(current), reported_next, Some(track_id));
        }
    }
    if queue.queue_items.is_empty() && queue.autoplay_items.is_empty() {
        return (None, None, None);
    }
    match renderer.current_track.as_ref() {
        Some(item) => (Some(normalized(item)), next(), Some(item.track_id)),
        None => (None, None, None),
    }
}

/// BLOCKING OPEN QUESTION: the Qobuz `queue_hash` (field #100) algorithm is
/// undocumented. Until it is verified, this returns `None`, which keeps
/// `queue_hashes_diverge` inert so it can NOT fire spurious resyncs. Flipping
/// this to a real implementation is the single switch that turns on divergence
/// detection.
fn compute_local_queue_hash(_queue: &QConnectQueueState) -> Option<Vec<u8>> {
    None
}

/// Algorithm-agnostic divergence seam. Only reports divergence when BOTH a
/// locally computed hash and a server-reported hash exist and differ. Because
/// `compute_local_queue_hash` returns `None` today, this is always `false`.
fn queue_hashes_diverge(queue: &QConnectQueueState) -> bool {
    match (
        compute_local_queue_hash(queue),
        queue.last_server_queue_hash.as_ref(),
    ) {
        (Some(local), Some(server)) => &local != server,
        _ => false,
    }
}

fn map_server_event(event: &QueueServerEvent, current: &QConnectQueueState) -> QueueEvent {
    let version = event
        .queue_version
        .unwrap_or_else(|| current.version.next_minor());
    match event.event_type {
        QueueEventType::SrvrCtrlQueueState => {
            let mut next = current.clone();
            next.version = version;
            next.queue_items = parse_queue_items(&event.payload, "tracks");
            next.shuffle_mode = parse_bool(&event.payload, "shuffle_mode", current.shuffle_mode);
            next.autoplay_mode = parse_bool(&event.payload, "autoplay_mode", current.autoplay_mode);
            next.autoplay_loading =
                parse_bool(&event.payload, "autoplay_loading", current.autoplay_loading);
            next.autoplay_items = parse_queue_items(&event.payload, "autoplay_tracks");

            if next.shuffle_mode {
                let parsed_shuffle = parse_usize_list(&event.payload, "shuffled_track_indexes");
                next.shuffle_order = if !parsed_shuffle.is_empty() {
                    Some(parsed_shuffle)
                } else {
                    current.shuffle_order.clone()
                };
            } else {
                next.shuffle_order = None;
            }

            // Surface the server queue_hash (field #100). Only overwrite when the
            // payload actually carries it, so an omitted hash leaves prior state.
            if let Some(server_hash) = parse_bytes(&event.payload, "server_queue_hash") {
                next.last_server_queue_hash = Some(server_hash);
            }

            QueueEvent::QueueStateReplaced {
                action_uuid: event.action_uuid.clone(),
                state: next,
            }
        }
        QueueEventType::SrvrCtrlQueueTracksAdded => QueueEvent::TracksAdded {
            action_uuid: event.action_uuid.clone(),
            version,
            tracks: parse_queue_items(&event.payload, "tracks"),
            shuffle_seed: parse_u64(&event.payload, "shuffle_seed"),
            autoplay_reset: parse_bool(&event.payload, "autoplay_reset", false),
            autoplay_loading: parse_bool(&event.payload, "autoplay_loading", false),
        },
        QueueEventType::SrvrCtrlQueueTracksLoaded => QueueEvent::TracksLoaded {
            action_uuid: event.action_uuid.clone(),
            version,
            tracks: parse_queue_items(&event.payload, "tracks"),
            queue_position: parse_u64(&event.payload, "queue_position"),
            shuffle_mode: parse_optional_bool(&event.payload, "shuffle_mode"),
            shuffle_seed: parse_u64(&event.payload, "shuffle_seed"),
            shuffle_pivot_queue_item_id: parse_u64(&event.payload, "shuffle_pivot_queue_item_id"),
            autoplay_reset: parse_bool(&event.payload, "autoplay_reset", false),
            autoplay_loading: parse_bool(&event.payload, "autoplay_loading", false),
        },
        QueueEventType::SrvrCtrlQueueTracksInserted => QueueEvent::TracksInserted {
            action_uuid: event.action_uuid.clone(),
            version,
            tracks: parse_queue_items(&event.payload, "tracks"),
            insert_after: parse_u64(&event.payload, "insert_after"),
            shuffle_seed: parse_u64(&event.payload, "shuffle_seed"),
            autoplay_reset: parse_bool(&event.payload, "autoplay_reset", false),
            autoplay_loading: parse_bool(&event.payload, "autoplay_loading", false),
        },
        QueueEventType::SrvrCtrlQueueTracksRemoved => QueueEvent::TracksRemoved {
            action_uuid: event.action_uuid.clone(),
            version,
            queue_item_ids: parse_queue_item_ids(&event.payload),
            autoplay_reset: parse_bool(&event.payload, "autoplay_reset", false),
            autoplay_loading: parse_bool(&event.payload, "autoplay_loading", false),
        },
        QueueEventType::SrvrCtrlQueueTracksReordered => QueueEvent::TracksReordered {
            action_uuid: event.action_uuid.clone(),
            version,
            queue_item_ids: parse_queue_item_ids(&event.payload),
            insert_after: parse_u64(&event.payload, "insert_after"),
            autoplay_reset: parse_bool(&event.payload, "autoplay_reset", false),
            autoplay_loading: parse_bool(&event.payload, "autoplay_loading", false),
        },
        QueueEventType::SrvrCtrlQueueCleared => QueueEvent::QueueCleared {
            action_uuid: event.action_uuid.clone(),
            version,
        },
        QueueEventType::SrvrCtrlShuffleModeSet => QueueEvent::ShuffleModeSet {
            action_uuid: event.action_uuid.clone(),
            version,
            shuffle_mode: parse_bool(&event.payload, "shuffle_mode", false),
            shuffle_seed: parse_u64(&event.payload, "shuffle_seed"),
            shuffle_pivot_queue_item_id: parse_u64(&event.payload, "shuffle_pivot_queue_item_id"),
            autoplay_reset: parse_bool(&event.payload, "autoplay_reset", false),
            autoplay_loading: parse_bool(&event.payload, "autoplay_loading", false),
        },
        QueueEventType::SrvrCtrlAutoplayModeSet => QueueEvent::AutoplayModeSet {
            action_uuid: event.action_uuid.clone(),
            version,
            autoplay_mode: parse_bool(&event.payload, "autoplay_mode", false),
            autoplay_reset: parse_bool(&event.payload, "autoplay_reset", false),
            autoplay_loading: parse_bool(&event.payload, "autoplay_loading", false),
        },
        QueueEventType::SrvrCtrlAutoplayTracksLoaded => QueueEvent::AutoplayTracksLoaded {
            action_uuid: event.action_uuid.clone(),
            version,
            tracks: parse_queue_items(&event.payload, "tracks"),
        },
        QueueEventType::SrvrCtrlAutoplayTracksRemoved => QueueEvent::AutoplayTracksRemoved {
            action_uuid: event.action_uuid.clone(),
            version,
            queue_item_ids: parse_queue_item_ids(&event.payload),
        },
        QueueEventType::SrvrCtrlQueueTracksAddedFromAutoplay => QueueEvent::TracksAdded {
            action_uuid: event.action_uuid.clone(),
            version,
            tracks: Vec::new(),
            shuffle_seed: None,
            autoplay_reset: false,
            autoplay_loading: false,
        },
        QueueEventType::SrvrCtrlQueueErrorMessage => QueueEvent::QueueError {
            action_uuid: event.action_uuid.clone(),
            version: Some(version),
            code: event
                .payload
                .get("error_code")
                .map(value_to_string)
                .unwrap_or_else(|| "remote_error".to_string()),
            message: event
                .payload
                .get("error_message")
                .map(value_to_string)
                .unwrap_or_else(|| "queue_error_message".to_string()),
        },
        // Session management events are intercepted in apply_server_event()
        // and should never reach map_server_event(). Treat as no-op if they do.
        _ => QueueEvent::QueueCleared {
            action_uuid: None,
            version: current.version,
        },
    }
}

fn map_renderer_server_command(command: &RendererServerCommand) -> Option<RendererCommand> {
    match command.command_type {
        RendererCommandType::SrvrRndrSetState => Some(RendererCommand::SetState {
            playing_state: parse_i32(&command.payload, "playing_state"),
            current_position_ms: parse_u64(&command.payload, "current_position"),
            current_track: parse_renderer_track(&command.payload, "current_track"),
            next_track: parse_renderer_track(&command.payload, "next_track"),
        }),
        RendererCommandType::SrvrRndrSetVolume => Some(RendererCommand::SetVolume {
            volume: parse_i32(&command.payload, "volume"),
            volume_delta: parse_i32(&command.payload, "volume_delta"),
        }),
        RendererCommandType::SrvrRndrSetActive => Some(RendererCommand::SetActive {
            active: parse_bool(&command.payload, "active", false),
        }),
        RendererCommandType::SrvrRndrSetMaxAudioQuality => {
            parse_i32(&command.payload, "max_audio_quality")
                .map(|max_audio_quality| RendererCommand::SetMaxAudioQuality { max_audio_quality })
        }
        RendererCommandType::SrvrRndrSetLoopMode => parse_i32(&command.payload, "loop_mode")
            .map(|loop_mode| RendererCommand::SetLoopMode { loop_mode }),
        RendererCommandType::SrvrRndrSetShuffleMode => Some(RendererCommand::SetShuffleMode {
            shuffle_mode: parse_bool(&command.payload, "shuffle_mode", false),
        }),
        RendererCommandType::SrvrRndrMuteVolume => Some(RendererCommand::MuteVolume {
            value: parse_bool(&command.payload, "value", false),
        }),
    }
}

fn parse_renderer_track(payload: &Value, field: &str) -> Option<QueueItem> {
    payload.get(field).and_then(parse_queue_item)
}

fn parse_queue_items(payload: &Value, field: &str) -> Vec<QueueItem> {
    payload
        .get(field)
        .and_then(Value::as_array)
        .map(|items| items.iter().filter_map(parse_queue_item).collect())
        .unwrap_or_default()
}

fn parse_queue_item(value: &Value) -> Option<QueueItem> {
    let track_context_uuid = value
        .get("track_context_uuid")
        .or_else(|| value.get("context_uuid"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();

    let track_id = value
        .get("track_id")
        .or_else(|| value.get("trackId"))
        .and_then(value_as_u64)?;

    let queue_item_id = value
        .get("queue_item_id")
        .or_else(|| value.get("queueItemId"))
        .and_then(value_as_u64)
        .unwrap_or(track_id);

    Some(QueueItem {
        track_context_uuid,
        track_id,
        queue_item_id,
    })
}

fn parse_queue_item_ids(payload: &Value) -> Vec<u64> {
    payload
        .get("queue_item_ids")
        .or_else(|| payload.get("queueItemsIds"))
        .and_then(Value::as_array)
        .map(|items| items.iter().filter_map(value_as_u64).collect())
        .unwrap_or_default()
}

fn parse_u64(payload: &Value, field: &str) -> Option<u64> {
    payload.get(field).and_then(value_as_u64)
}

/// Parse a JSON byte array (e.g. the server `queue_hash` field #100) into bytes.
/// Returns `None` when absent/null so an omitted hash does not clobber state.
fn parse_bytes(payload: &Value, field: &str) -> Option<Vec<u8>> {
    payload.get(field).and_then(Value::as_array).map(|entries| {
        entries
            .iter()
            .filter_map(value_as_u64)
            .filter_map(|value| u8::try_from(value).ok())
            .collect()
    })
}

fn parse_bool(payload: &Value, field: &str, default: bool) -> bool {
    payload
        .get(field)
        .and_then(Value::as_bool)
        .unwrap_or(default)
}

fn parse_optional_bool(payload: &Value, field: &str) -> Option<bool> {
    payload.get(field).and_then(Value::as_bool)
}

fn parse_i32(payload: &Value, field: &str) -> Option<i32> {
    payload.get(field).and_then(value_as_i32)
}

fn parse_usize_list(payload: &Value, field: &str) -> Vec<usize> {
    payload
        .get(field)
        .and_then(Value::as_array)
        .map(|entries| {
            entries
                .iter()
                .filter_map(value_as_u64)
                .filter_map(|value| usize::try_from(value).ok())
                .collect()
        })
        .unwrap_or_default()
}

fn value_as_u64(value: &Value) -> Option<u64> {
    value
        .as_u64()
        .or_else(|| value.as_i64().and_then(|entry| u64::try_from(entry).ok()))
}

fn value_as_i32(value: &Value) -> Option<i32> {
    value
        .as_i64()
        .and_then(|entry| i32::try_from(entry).ok())
        .or_else(|| value.as_u64().and_then(|entry| i32::try_from(entry).ok()))
}

fn value_to_string(value: &Value) -> String {
    value
        .as_str()
        .map(ToString::to_string)
        .unwrap_or_else(|| value.to_string())
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn pending_active_renderer_id_from_payload(payload: &Value) -> Option<i32> {
    payload
        .get("renderer_id")
        .or_else(|| payload.get("active_renderer_id"))
        .and_then(Value::as_i64)
        .and_then(|value| i32::try_from(value).ok())
}

fn session_management_event_completes_pending_action(
    pending: &PendingQueueAction,
    event_type: &QueueEventType,
    payload: &Value,
) -> bool {
    if pending.is_transport_control_action
        && matches!(event_type, QueueEventType::SrvrCtrlRendererStateUpdated)
    {
        // Transport control SET_PLAYER_STATE commands do not get a dedicated
        // action_uuid ack. The first renderer state update is the practical
        // completion signal; otherwise rapid next/previous presses stay
        // blocked behind a stale pending slot.
        return true;
    }

    if pending.is_set_loop_mode_action && matches!(event_type, QueueEventType::SrvrCtrlLoopModeSet)
    {
        // Loop mode changes come back as session-management events without a
        // stable action_uuid ack. Treat the first loop-mode-set echo as the
        // completion signal so repeat toggles are not blocked behind the
        // generic 10s pending timeout.
        return true;
    }

    if pending.is_set_volume_action && matches!(event_type, QueueEventType::SrvrCtrlVolumeChanged) {
        // Volume changes come back as session-management events without a
        // stable action_uuid ack. Treat the first volume-changed echo as the
        // completion signal so a rapid volume drag is not blocked behind the
        // generic 10s pending timeout.
        return true;
    }

    if !pending.is_set_active_renderer_action {
        return false;
    }

    let Some(expected_renderer_id) = pending.expected_active_renderer_id else {
        return false;
    };

    match event_type {
        QueueEventType::SrvrCtrlActiveRendererChanged | QueueEventType::SrvrCtrlSessionState => {
            payload
                .get("active_renderer_id")
                .and_then(Value::as_i64)
                .and_then(|value| i32::try_from(value).ok())
                == Some(expected_renderer_id)
        }
        _ => false,
    }
}

/// Post-lock work returned by [`QconnectApp::apply_session_management_event`].
/// The host runs the engine side-effects (remote loop mode, local-playback
/// handoff, projection alignment) from these flags in order, then drives the
/// freeze + watchdog via [`QconnectApp::freeze_active_renderer_projection`] /
/// [`QconnectApp::arm_renderer_watchdog`].
#[derive(Debug, Default, Clone)]
pub struct SessionApplyOutcome {
    /// Active renderer whose remote projection should be re-aligned into the engine.
    pub remote_projection_renderer_id: Option<i32>,
    /// Stop local playback because an active peer renderer now owns playback.
    pub sync_local_playback: bool,
    /// Apply this remote loop mode to the engine.
    pub apply_loop_mode: Option<i32>,
    /// Active peer renderer left gracefully (ACTIVE_DISCONNECTED) — freeze it.
    pub disconnected_renderer_id: Option<i32>,
    /// Arm the 12s liveness watchdog for (renderer_id, generation).
    pub watchdog_arm: Option<(i32, u64)>,
}

/// Bump the watchdog epoch, invalidating any in-flight 12s liveness task.
/// Returns the new generation (captured when arming so the spawned task knows
/// which epoch it belongs to).
fn bump_watchdog_generation(state: &mut QconnectRemoteSyncState) -> u64 {
    state.watchdog_generation = state.watchdog_generation.wrapping_add(1);
    state.watchdog_generation
}

impl<TTransport, TSink> QconnectApp<TTransport, TSink>
where
    TTransport: WsTransport + 'static,
    TSink: QconnectEventSink + 'static,
{
    /// Apply a server session-management event (types 81-87, 97-101) to the
    /// shared remote-sync accumulator under ONE lock, returning the post-lock
    /// work the host must drive.
    ///
    /// Local identity is injected as `identity` (`refresh_local_renderer_id`
    /// takes it instead of resolving device-info itself), and the post-lock
    /// dispatch is RETURNED via [`SessionApplyOutcome`] rather than run inline —
    /// the engine materialization stays host-side because it is the
    /// renderer-engine seam. The early `return`s (missing required fields) yield
    /// a default outcome so the host's post-lock block does nothing.
    pub async fn apply_session_management_event(
        &self,
        message_type: &str,
        payload: &Value,
        identity: &LocalIdentity,
    ) -> SessionApplyOutcome {
        let mut remote_projection_renderer_id: Option<i32> = None;
        let mut sync_local_playback = false;
        let mut apply_loop_mode: Option<i32> = None;
        let mut disconnected_renderer_id: Option<i32> = None;
        let mut watchdog_arm: Option<(i32, u64)> = None;
        let mut state = self.sync.lock().await;
        match message_type {
            "MESSAGE_TYPE_SRVR_CTRL_SESSION_STATE" => {
                if let Some(uuid) = payload.get("session_uuid").and_then(Value::as_str) {
                    state.session.session_uuid = Some(uuid.to_string());
                }
                state.session.active_renderer_id = normalize_active_renderer_id(
                    payload.get("active_renderer_id").and_then(Value::as_i64),
                );
                if let Some(loop_mode) = payload
                    .get("loop_mode")
                    .and_then(Value::as_i64)
                    .and_then(|value| i32::try_from(value).ok())
                {
                    state.session_loop_mode = Some(loop_mode);
                    apply_loop_mode = Some(loop_mode);
                }
                if let (Some(active_renderer_id), Some(loop_mode)) =
                    (state.session.active_renderer_id, state.session_loop_mode)
                {
                    let renderer_state =
                        ensure_session_renderer_state(&mut state, active_renderer_id);
                    renderer_state.loop_mode = Some(loop_mode);
                    renderer_state.updated_at_ms = now_ms();
                }
                sync_session_renderer_active_flags(&mut state);
                sync_local_playback = true;
            }
            "MESSAGE_TYPE_SRVR_CTRL_ADD_RENDERER" => {
                if let Some(renderer_id) = payload.get("renderer_id").and_then(Value::as_i64) {
                    let renderer_id = renderer_id as i32;
                    // Don't add duplicates
                    if !state
                        .session
                        .renderers
                        .iter()
                        .any(|r| r.renderer_id == renderer_id)
                    {
                        let device_info = payload.get("device_info");
                        state.session.renderers.push(QconnectRendererInfo {
                            renderer_id,
                            device_uuid: device_info
                                .and_then(|d| d.get("device_uuid"))
                                .and_then(Value::as_str)
                                .map(String::from),
                            friendly_name: device_info
                                .and_then(|d| d.get("friendly_name"))
                                .and_then(Value::as_str)
                                .map(String::from),
                            brand: device_info
                                .and_then(|d| d.get("brand"))
                                .and_then(Value::as_str)
                                .map(String::from),
                            model: device_info
                                .and_then(|d| d.get("model"))
                                .and_then(Value::as_str)
                                .map(String::from),
                            device_type: device_info
                                .and_then(|d| d.get("device_type"))
                                .and_then(Value::as_i64)
                                .map(|v| v as i32),
                            volume_remote_control: device_info
                                .and_then(|d| d.get("capabilities"))
                                .and_then(|c| c.get("volume_remote_control"))
                                .and_then(Value::as_i64)
                                .map(|v| v as i32),
                        });
                        refresh_local_renderer_id(&mut state.session, identity);
                    }
                    let _ = ensure_session_renderer_state(&mut state, renderer_id);
                    sync_session_renderer_active_flags(&mut state);
                }
            }
            "MESSAGE_TYPE_SRVR_CTRL_UPDATE_RENDERER" => {
                if let Some(renderer_id) = payload.get("renderer_id").and_then(Value::as_i64) {
                    let renderer_id = renderer_id as i32;
                    if let Some(existing) = state
                        .session
                        .renderers
                        .iter_mut()
                        .find(|r| r.renderer_id == renderer_id)
                    {
                        let device_info = payload.get("device_info");
                        if let Some(device_uuid) = device_info
                            .and_then(|d| d.get("device_uuid"))
                            .and_then(Value::as_str)
                        {
                            existing.device_uuid = Some(device_uuid.to_string());
                        }
                        if let Some(name) = device_info
                            .and_then(|d| d.get("friendly_name"))
                            .and_then(Value::as_str)
                        {
                            existing.friendly_name = Some(name.to_string());
                        }
                        if let Some(brand) = device_info
                            .and_then(|d| d.get("brand"))
                            .and_then(Value::as_str)
                        {
                            existing.brand = Some(brand.to_string());
                        }
                        if let Some(model) = device_info
                            .and_then(|d| d.get("model"))
                            .and_then(Value::as_str)
                        {
                            existing.model = Some(model.to_string());
                        }
                        if let Some(device_type) = device_info
                            .and_then(|d| d.get("device_type"))
                            .and_then(Value::as_i64)
                        {
                            existing.device_type = Some(device_type as i32);
                        }
                        if let Some(vrc) = device_info
                            .and_then(|d| d.get("capabilities"))
                            .and_then(|c| c.get("volume_remote_control"))
                            .and_then(Value::as_i64)
                        {
                            existing.volume_remote_control = Some(vrc as i32);
                        }
                        refresh_local_renderer_id(&mut state.session, identity);
                    }
                    let _ = ensure_session_renderer_state(&mut state, renderer_id);
                    sync_session_renderer_active_flags(&mut state);
                }
            }
            "MESSAGE_TYPE_SRVR_CTRL_REMOVE_RENDERER" => {
                if let Some(renderer_id) = payload.get("renderer_id").and_then(Value::as_i64) {
                    let renderer_id = renderer_id as i32;
                    state
                        .session
                        .renderers
                        .retain(|r| r.renderer_id != renderer_id);
                    state.session_renderer_states.remove(&renderer_id);
                    refresh_local_renderer_id(&mut state.session, identity);
                    sync_session_renderer_active_flags(&mut state);
                }
            }
            "MESSAGE_TYPE_SRVR_CTRL_ACTIVE_RENDERER_CHANGED" => {
                state.session.active_renderer_id = normalize_active_renderer_id(
                    payload.get("active_renderer_id").and_then(Value::as_i64),
                );
                if let (Some(active_renderer_id), Some(loop_mode)) =
                    (state.session.active_renderer_id, state.session_loop_mode)
                {
                    let renderer_state =
                        ensure_session_renderer_state(&mut state, active_renderer_id);
                    renderer_state.loop_mode = Some(loop_mode);
                    renderer_state.updated_at_ms = now_ms();
                }
                apply_loop_mode = state.session_loop_mode;
                sync_session_renderer_active_flags(&mut state);
                remote_projection_renderer_id = state.session.active_renderer_id;
                sync_local_playback = true;
                // An active-renderer change disarms any pending liveness task.
                bump_watchdog_generation(&mut state);
            }
            "MESSAGE_TYPE_SRVR_CTRL_RENDERER_STATE_UPDATED" => {
                let Some(renderer_id) = payload.get("renderer_id").and_then(Value::as_i64) else {
                    return SessionApplyOutcome::default();
                };
                let player_state = payload.get("player_state");
                let renderer_state = ensure_session_renderer_state(&mut state, renderer_id as i32);

                if let Some(playing_state) = player_state
                    .and_then(|value| value.get("playing_state"))
                    .and_then(Value::as_i64)
                    .and_then(|value| i32::try_from(value).ok())
                {
                    renderer_state.playing_state = Some(playing_state);
                }

                if let Some(current_position_ms) = player_state
                    .and_then(|value| value.get("current_position"))
                    .and_then(Value::as_i64)
                    .and_then(|value| u64::try_from(value).ok())
                {
                    renderer_state.current_position_ms = Some(current_position_ms);
                }

                if let Some(current_queue_item_id) = player_state
                    .and_then(|value| value.get("current_queue_item_id"))
                    .and_then(Value::as_i64)
                {
                    renderer_state.current_queue_item_id =
                        u64::try_from(current_queue_item_id).ok();
                }

                renderer_state.updated_at_ms = now_ms();
                // Snapshot the just-written playing_state for the watchdog decision
                // (the &mut borrow ends here so we can re-read state.session below).
                let this_playing_state = renderer_state.playing_state;
                remote_projection_renderer_id = Some(renderer_id as i32);
                sync_local_playback = true;

                let is_active_peer = state.session.active_renderer_id == Some(renderer_id as i32)
                    && is_peer_renderer_active(&state.session)
                    && renderer_id != -1;

                // Graceful disconnect. status==ACTIVE_DISCONNECTED(2) for the
                // active remote renderer (id != -1) means the renderer left
                // cleanly — freeze the projection so it stops lying.
                let status =
                    RendererStatus::from_wire(payload.get("status").and_then(Value::as_i64));
                if status == RendererStatus::ActiveDisconnected && is_active_peer {
                    disconnected_renderer_id = Some(renderer_id as i32);
                }

                // Liveness watchdog. Any RENDERER_STATE_UPDATED for the
                // active peer resets the timer (bump generation); arm a fresh 12s
                // task only while PLAYING. A non-playing update disarms (bump
                // only, no spawn).
                let new_generation = bump_watchdog_generation(&mut state);
                if should_arm_renderer_watchdog(this_playing_state, is_active_peer) {
                    watchdog_arm = Some((renderer_id as i32, new_generation));
                }
            }
            "MESSAGE_TYPE_SRVR_CTRL_VOLUME_CHANGED" => {
                let Some(renderer_id) = payload.get("renderer_id").and_then(Value::as_i64) else {
                    return SessionApplyOutcome::default();
                };
                let Some(volume) = payload
                    .get("volume")
                    .and_then(Value::as_i64)
                    .and_then(|value| i32::try_from(value).ok())
                else {
                    return SessionApplyOutcome::default();
                };

                let renderer_state = ensure_session_renderer_state(&mut state, renderer_id as i32);
                renderer_state.volume = Some(volume);
                renderer_state.updated_at_ms = now_ms();
            }
            "MESSAGE_TYPE_SRVR_CTRL_VOLUME_MUTED" => {
                let Some(renderer_id) = payload.get("renderer_id").and_then(Value::as_i64) else {
                    return SessionApplyOutcome::default();
                };
                let Some(muted) = payload.get("value").and_then(Value::as_bool) else {
                    return SessionApplyOutcome::default();
                };

                let renderer_state = ensure_session_renderer_state(&mut state, renderer_id as i32);
                renderer_state.muted = Some(muted);
                renderer_state.updated_at_ms = now_ms();
            }
            "MESSAGE_TYPE_SRVR_CTRL_MAX_AUDIO_QUALITY_CHANGED" => {
                let Some(renderer_id) = payload.get("renderer_id").and_then(Value::as_i64) else {
                    return SessionApplyOutcome::default();
                };
                let Some(max_audio_quality) = payload
                    .get("max_audio_quality")
                    .and_then(Value::as_i64)
                    .and_then(|value| i32::try_from(value).ok())
                else {
                    return SessionApplyOutcome::default();
                };

                let renderer_state = ensure_session_renderer_state(&mut state, renderer_id as i32);
                renderer_state.max_audio_quality = Some(max_audio_quality);
                renderer_state.updated_at_ms = now_ms();
            }
            "MESSAGE_TYPE_SRVR_CTRL_LOOP_MODE_SET" => {
                let Some(loop_mode) = payload
                    .get("loop_mode")
                    .and_then(Value::as_i64)
                    .and_then(|value| i32::try_from(value).ok())
                else {
                    return SessionApplyOutcome::default();
                };
                state.session_loop_mode = Some(loop_mode);
                apply_loop_mode = Some(loop_mode);
                if let Some(active_renderer_id) = state.session.active_renderer_id {
                    let renderer_state =
                        ensure_session_renderer_state(&mut state, active_renderer_id);
                    renderer_state.loop_mode = Some(loop_mode);
                    renderer_state.updated_at_ms = now_ms();
                }
            }
            _ => {}
        }

        SessionApplyOutcome {
            remote_projection_renderer_id,
            sync_local_playback,
            apply_loop_mode,
            disconnected_renderer_id,
            watchdog_arm,
        }
    }

    /// Arm the generation-guarded 12s renderer-liveness watchdog. Spawns
    /// a task holding a cheap clone of self. On wake it re-locks the sync
    /// accumulator and no-ops unless its captured epoch is still current AND the
    /// renderer is still the active peer AND still nominally PLAYING; only then
    /// does it freeze the projection and emit `RendererUnreachable`. Modeled on
    /// `watch_pending_action_timeout`.
    pub fn arm_renderer_watchdog(&self, renderer_id: i32, generation: u64) {
        let app = self.clone();
        tokio::spawn(async move {
            app.run_renderer_watchdog(renderer_id, generation).await;
        });
    }

    async fn run_renderer_watchdog(&self, renderer_id: i32, generation: u64) {
        tokio::time::sleep(Duration::from_millis(QCONNECT_RENDERER_LOST_TIMEOUT_MS)).await;
        let fire = {
            let state = self.sync.lock().await;
            state.watchdog_generation == generation
                && state.session.active_renderer_id == Some(renderer_id)
                && is_peer_renderer_active(&state.session)
                && state
                    .session_renderer_states
                    .get(&renderer_id)
                    .and_then(|r| r.playing_state)
                    == Some(PLAYING_STATE_PLAYING)
        };
        if fire {
            log::warn!(
                "[QConnect] Renderer {renderer_id} silent for {}ms — marking unreachable",
                QCONNECT_RENDERER_LOST_TIMEOUT_MS
            );
            self.freeze_active_renderer_projection(
                renderer_id,
                QconnectAppEvent::RendererUnreachable { renderer_id },
            )
            .await;
        }
    }

    /// Force the active renderer's cached projection to UNKNOWN/stopped and emit
    /// the freeze event through the sink. Shared by ACTIVE_DISCONNECTED and the
    /// silence watchdog. The sink must handle `RendererUnreachable` /
    /// `RendererDisconnected` without routing back into apply or calling this
    /// helper again (pibuz's only logs them), so it cannot re-arm the watchdog
    /// or recurse.
    pub async fn freeze_active_renderer_projection(
        &self,
        renderer_id: i32,
        freeze_event: QconnectAppEvent,
    ) {
        {
            let mut state = self.sync.lock().await;
            let renderer_state = ensure_session_renderer_state(&mut state, renderer_id);
            renderer_state.playing_state = Some(PLAYING_STATE_UNKNOWN);
            renderer_state.updated_at_ms = now_ms();
        }
        self.sink.on_event(freeze_event).await;
    }
}

/// Prior-state snapshot captured from the sync accumulator BEFORE a SESSION_STATE
/// frame is applied, plus the server's classified active state derived from the
/// incoming payload. Drives takeover arbitration after the apply.
#[derive(Debug, Clone, Copy)]
pub(crate) struct SessionStateTakeoverInput {
    pub(crate) was_active: bool,
    /// The incoming SESSION_STATE names no active renderer.
    pub(crate) server_idle: bool,
}

/// Preview the first 8 `track_id`s under `payload[key]` for diagnostic emits.
/// Pure.
pub(crate) fn queue_payload_track_preview(payload: &Value, key: &str) -> Vec<i64> {
    payload
        .get(key)
        .and_then(Value::as_array)
        .map(|tracks| {
            tracks
                .iter()
                .filter_map(|track| track.get("track_id").and_then(Value::as_i64))
                .take(8)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default()
}

impl<TTransport, TSink> QconnectApp<TTransport, TSink>
where
    TTransport: WsTransport + 'static,
    TSink: QconnectEventSink + 'static,
{
    /// Capture `was_active` from the current (pre-apply) sync state and whether
    /// the incoming SESSION_STATE names no active renderer. Pure-ish read;
    /// takes no decision. Locks `self.sync` (the same accumulator the apply
    /// path mutates).
    pub(crate) async fn capture_session_state_takeover_input(
        &self,
        payload: &Value,
    ) -> SessionStateTakeoverInput {
        let st = self.sync.lock().await;
        let was_active = is_local_renderer_active(&st.session);
        // Normalize identically to the apply path (`normalize_active_renderer_id`):
        // the cloud encodes "no active renderer" as `active_renderer_id: -1`, so a
        // raw parse would read -1 as a peer holding the slot. Filtering `>= 0`
        // maps -1 (and any negative sentinel) to None, the genuine idle state.
        let server_idle =
            normalize_active_renderer_id(payload.get("active_renderer_id").and_then(Value::as_i64))
                .is_none();
        SessionStateTakeoverInput {
            was_active,
            server_idle,
        }
    }

    /// Clear the pending action slot iff it still matches `action_uuid`. Used for
    /// replies that are not reducer-correlated (set-active, ask-for-state). Locks
    /// `self.state` (NEVER co-locked with `self.sync`).
    pub async fn clear_pending_if_matches(&self, action_uuid: &str) {
        let mut state = self.state.lock().await;
        let pending_matches = state
            .pending
            .current()
            .map(|pending| pending.uuid == action_uuid)
            .unwrap_or(false);
        if pending_matches {
            state.pending.clear();
        }
    }

    /// Guarded `CtrlSrvrSetActiveRenderer` sender. No-ops when the target equals
    /// the current active renderer or the id is invalid. Never resets reconnect
    /// counters (#358 latch untouched). The request payload is
    /// `{ "renderer_id": <i32> }`.
    pub(crate) async fn send_set_active_renderer(
        &self,
        target_renderer_id: i32,
    ) -> Result<bool, String> {
        if target_renderer_id < 0 {
            return Ok(false);
        }
        {
            let st = self.sync.lock().await;
            if st.session.active_renderer_id == Some(target_renderer_id) {
                return Ok(false);
            }
        }
        let payload = serde_json::json!({ "renderer_id": target_renderer_id });
        let command = self
            .build_queue_command(QueueCommandType::CtrlSrvrSetActiveRenderer, payload)
            .await;
        let uuid = self
            .send_queue_command(command)
            .await
            .map_err(|err| format!("send set_active_renderer failed: {err}"))?;
        self.clear_pending_if_matches(&uuid).await;
        Ok(true)
    }

    /// Ask the currently-active renderer for its full state. No-op when no
    /// active renderer is known. The reply is not reducer-correlated, so its
    /// pending slot is cleared immediately.
    pub async fn ask_for_active_renderer_state(&self) -> Result<bool, String> {
        let active_id = {
            let st = self.sync.lock().await;
            st.session.active_renderer_id
        };
        let Some(active_id) = active_id else {
            return Ok(false);
        };
        let payload = serde_json::json!({ "renderer_id": active_id });
        let cmd = self
            .build_queue_command(QueueCommandType::CtrlSrvrAskForRendererState, payload)
            .await;
        let uuid = self
            .send_queue_command(cmd)
            .await
            .map_err(|err| format!("send ask_for_renderer_state failed: {err}"))?;
        self.clear_pending_if_matches(&uuid).await;
        Ok(true)
    }

    /// Ask the server for the current queue state (Lagged-recovery / generic
    /// re-sync). The reply is not reducer-correlated, so its pending slot is
    /// cleared.
    pub(crate) async fn ask_for_queue_state(&self) -> Result<(), String> {
        let cmd = self
            .build_queue_command(
                QueueCommandType::CtrlSrvrAskForQueueState,
                serde_json::json!({}),
            )
            .await;
        let uuid = self
            .send_queue_command(cmd)
            .await
            .map_err(|err| format!("send ask_for_queue_state failed: {err}"))?;
        self.clear_pending_if_matches(&uuid).await;
        Ok(())
    }
}

/// Attempt budget for the Lagged-recovery re-AskForQueueState loop.
const QCONNECT_REASK_QUEUE_STATE_MAX_ATTEMPTS: u32 = 5;

/// Host-provided seams for the session loop. `run_session_loop` calls these
/// for the bits that must stay host-side: the lifecycle gating (depends on the
/// host's runtime ownership), the reconnect-exhausted teardown, controller
/// bootstrap, the renderer-join reports (which read the engine's track
/// duration), and the raw error surface.
// clippy 1.99 `double_must_use` fires on `#[async_trait]`'s output, not on
// this code; see `qbz_models::FrontendAdapter`.
#[allow(
    unknown_lints,
    clippy::double_must_use,
    reason = "fires on #[async_trait]'s generated code, not on this trait"
)]
#[async_trait]
pub trait SessionLoopHost: Send + Sync {
    /// Surface a lifecycle transition. The host gates + dedups this (publishes
    /// it only while a runtime is still alive).
    async fn update_lifecycle(&self, state: QconnectLifecycleState);
    /// Re-bootstrap controller presence after a reconnect (JoinSession + ask
    /// queue state). Logs its own errors.
    async fn bootstrap_after_reconnect(&self);
    /// Renderer JoinSession + initial reports for `session_uuid` (reads the
    /// current track duration from the host's engine). Idempotent per uuid.
    async fn deferred_renderer_join(&self, session_uuid: String, reason: i32);
    /// Handle MaxReconnectAttemptsExceeded: set Exhausted + last_error, drop
    /// the runtime unless idle-retry is active, surface the terminal status.
    /// Returns true if the loop should break (terminate), false to keep idling.
    async fn on_reconnect_exhausted(
        &self,
        attempts: u32,
        last_reason: String,
        idle_retry_active: bool,
    ) -> bool;
    /// Surface a transport-handling error.
    async fn on_loop_error(&self, message: String);
}

/// Hex preview of up to `max_bytes` bytes for diagnostic logging.
fn hex_preview(data: &[u8], max_bytes: usize) -> String {
    let take = data.len().min(max_bytes);
    let hex: String = data[..take]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<Vec<_>>()
        .join("");
    if data.len() > max_bytes {
        format!("{hex}...({}B total)", data.len())
    } else {
        hex
    }
}

impl<TTransport, TSink> QconnectApp<TTransport, TSink>
where
    TTransport: WsTransport + 'static,
    TSink: QconnectEventSink + 'static,
{
    /// The transport event loop: consumes transport events and drives takeover
    /// arbitration / deferred renderer join / reconnect resync / Lagged re-ask,
    /// routing diagnostics + lifecycle through `self.sink` + the injected
    /// `host`. The host-coupled seams (lifecycle gating, teardown, bootstrap,
    /// renderer-join, raw error) go through `host`.
    pub async fn run_session_loop(
        &self,
        host: Arc<dyn SessionLoopHost>,
        mut transport_rx: tokio::sync::broadcast::Receiver<TransportEvent>,
        idle_retry_active: bool,
    ) {
        // NOTE: `transport_rx` is subscribed by the host SYNCHRONOUSLY before
        // this task is spawned (and before any further await), so the receiver is
        // live before the WS handshake can emit its initial events. tokio
        // broadcast has no replay — subscribing here, inside the spawned task,
        // would race those events and silently drop them.
        log::info!("[QConnect/EventLoop] Started listening for transport events");
        let mut renderer_joined = false;
        let mut has_disconnected = false;
        // Budget for re-AskForQueueState after Lagged broadcast drops,
        // until the session_uuid is confirmed. Reset on disconnect.
        let mut lagged_reask_attempts: u32 = 0;
        loop {
            match transport_rx.recv().await {
                Ok(event) => {
                    // On every SESSION_STATE, capture our prior active/playing
                    // state + classify the server's active renderer BEFORE the sink
                    // applies the new state, so takeover arbitration runs on the
                    // prior snapshot once the apply lands below.
                    let mut takeover_input: Option<SessionStateTakeoverInput> = None;
                    if let TransportEvent::InboundQueueServerEvent(ref evt) = event {
                        if evt.message_type() == "MESSAGE_TYPE_SRVR_CTRL_SESSION_STATE" {
                            takeover_input = Some(
                                self.capture_session_state_takeover_input(&evt.payload)
                                    .await,
                            );
                            if !renderer_joined {
                                if let Some(session_uuid) =
                                    evt.payload.get("session_uuid").and_then(|v| v.as_str())
                                {
                                    renderer_joined = true;
                                    host.deferred_renderer_join(
                                        session_uuid.to_string(),
                                        deferred_join_reason(has_disconnected),
                                    )
                                    .await;
                                } else {
                                    log::warn!("[QConnect] SESSION_STATE received but no session_uuid in payload: {}", evt.payload);
                                }
                            }
                        }
                    }
                    match &event {
                        TransportEvent::Connected => {
                            log::info!("[QConnect/Transport] WebSocket connected");
                        }
                        TransportEvent::Disconnected => {
                            log::warn!("[QConnect/Transport] WebSocket disconnected — resetting renderer_joined flag");
                            renderer_joined = false;
                            has_disconnected = true;
                            lagged_reask_attempts = 0;
                            // Surface "Reconnecting", but only if we're
                            // not in a teardown path (Off/Exhausted). The host gates
                            // this on a live runtime.
                            host.update_lifecycle(QconnectLifecycleState::Reconnecting)
                                .await;
                        }
                        TransportEvent::Authenticated => {
                            log::info!("[QConnect/Transport] Authenticated with JWT");
                        }
                        TransportEvent::Subscribed => {
                            log::info!("[QConnect/Transport] Subscribed to channels");
                            // Re-bootstrap only after a reconnection (not on initial
                            // connect, where connect() already bootstraps).
                            if has_disconnected {
                                log::info!("[QConnect] Re-bootstrapping after reconnect...");
                                host.bootstrap_after_reconnect().await;
                                // Resync renderer state too, not just the queue.
                                if let Err(err) = self.ask_for_active_renderer_state().await {
                                    log::warn!("[QConnect] AskForRendererState after reconnect failed: {err}");
                                }
                                // Signal the host that the post-reconnect resync
                                // has been issued.
                                self.sink.on_event(QconnectAppEvent::ResyncComplete).await;
                            }
                        }
                        TransportEvent::KeepalivePingSent => {
                            log::debug!("[QConnect/Transport] Keepalive ping sent");
                        }
                        TransportEvent::KeepalivePongReceived => {
                            log::debug!("[QConnect/Transport] Keepalive pong received");
                        }
                        TransportEvent::ReconnectScheduled {
                            attempt,
                            backoff_ms,
                            reason,
                        } => {
                            log::warn!("[QConnect/Transport] Reconnect scheduled: attempt={} backoff={}ms reason={}", attempt, backoff_ms, reason);
                        }
                        TransportEvent::InboundQueueServerEvent(evt) => {
                            log::info!(
                                "[QConnect] <-- Inbound queue event: {} payload={}",
                                evt.message_type(),
                                evt.payload
                            );
                            self.sink
                                .on_event(QconnectAppEvent::Diagnostic {
                                    channel: "qconnect:inbound_queue_event".to_string(),
                                    level: "info".to_string(),
                                    payload: serde_json::json!({
                                        "message_type": evt.message_type(),
                                        "action_uuid": evt.action_uuid.clone(),
                                        "queue_version": evt.queue_version,
                                        "track_count": evt.payload.get("tracks").and_then(|value| value.as_array()).map(|tracks| tracks.len()).unwrap_or(0),
                                        "autoplay_track_count": evt.payload.get("autoplay_tracks").and_then(|value| value.as_array()).map(|tracks| tracks.len()).unwrap_or(0),
                                        "preview_track_ids": queue_payload_track_preview(&evt.payload, "tracks"),
                                        "preview_autoplay_track_ids": queue_payload_track_preview(&evt.payload, "autoplay_tracks"),
                                    }),
                                })
                                .await;
                        }
                        TransportEvent::InboundRendererServerCommand(cmd) => {
                            log::info!(
                                "[QConnect] <-- Inbound renderer command: {} payload={}",
                                cmd.message_type(),
                                cmd.payload
                            );
                        }
                        TransportEvent::InboundFrameDecoded {
                            cloud_message_type,
                            payload_size,
                        } => {
                            log::info!(
                                "[QConnect/Transport] <-- Frame decoded: cloud_type={} size={}",
                                cloud_message_type,
                                payload_size
                            );
                        }
                        TransportEvent::InboundPayloadBytes {
                            cloud_message_type,
                            payload,
                        } => {
                            log::info!("[QConnect/Transport] <-- Payload bytes: cloud_type={} len={} hex={}", cloud_message_type, payload.len(), hex_preview(payload, 64));
                        }
                        TransportEvent::OutboundSent {
                            message_type,
                            action_uuid,
                        } => {
                            log::info!(
                                "[QConnect/Transport] --> Outbound sent: {} uuid={}",
                                message_type,
                                action_uuid
                            );
                        }
                        TransportEvent::TransportError { stage, message } => {
                            log::error!(
                                "[QConnect/Transport] Error: stage={} message={}",
                                stage,
                                message
                            );
                        }
                        TransportEvent::CloudError {
                            msg_id,
                            code,
                            descr,
                        } => {
                            log::warn!(
                                "[QConnect/Transport] Cloud rejected session: msg_id={} code={} descr={:?} (issue #358)",
                                msg_id,
                                code,
                                descr
                            );
                            self.sink
                                .on_event(QconnectAppEvent::Diagnostic {
                                    channel: "qconnect:cloud_error".to_string(),
                                    level: "warning".to_string(),
                                    payload: serde_json::json!({
                                        "msg_id": msg_id,
                                        "code": code,
                                        "descr": descr,
                                    }),
                                })
                                .await;
                        }
                        TransportEvent::InboundReceived(_envelope) => {
                            log::info!("[QConnect/Transport] <-- InboundReceived (JSON envelope)");
                        }
                        TransportEvent::SessionEstablished => {
                            log::info!(
                                "[QConnect/Transport] Session established — backoff counters reset"
                            );
                            host.update_lifecycle(QconnectLifecycleState::Connected)
                                .await;
                        }
                        TransportEvent::MaxReconnectAttemptsExceeded {
                            attempts,
                            last_reason,
                        } => {
                            log::error!(
                                "[QConnect/Transport] Max reconnect attempts exceeded: attempts={} last_reason={}",
                                attempts,
                                last_reason
                            );
                            self.sink
                                .on_event(QconnectAppEvent::Diagnostic {
                                    channel: "qconnect:max_reconnect_attempts_exceeded".to_string(),
                                    level: "error".to_string(),
                                    payload: serde_json::json!({
                                        "attempts": attempts,
                                        "last_reason": last_reason,
                                    }),
                                })
                                .await;
                            // The host owns the runtime/teardown. It sets
                            // Exhausted + last_error, drops the runtime unless idle-
                            // retry is active, surfaces the terminal status, and tells
                            // us whether to break (terminate) or keep idling.
                            let should_break = host
                                .on_reconnect_exhausted(
                                    *attempts,
                                    last_reason.clone(),
                                    idle_retry_active,
                                )
                                .await;
                            if should_break {
                                break;
                            }
                            // idle_retry_active: keep the loop alive for the
                            // re-armed transport; skip the reducer for this terminal
                            // diagnostic and wait for the next event.
                            continue;
                        }
                    }
                    if let Err(err) = self.handle_transport_event(event).await {
                        let message = format!("qconnect app transport handling error: {err}");
                        log::error!("{message}");
                        host.on_loop_error(message).await;
                    }
                    // Now that the sink has applied the SESSION_STATE: reclaim the
                    // slot we held before a drop, and nothing else. This renderer
                    // never decides on its own to become the output — a phone
                    // casting to it, or handing it the session over the LAN,
                    // does. Never resets reconnect counters (#358 latch untouched).
                    if let Some(input) = takeover_input {
                        if should_reclaim_render(input.was_active, input.server_idle) {
                            let local_id = {
                                let st = self.sync.lock().await;
                                st.session.local_renderer_id
                            };
                            if let Some(local_id) = local_id {
                                log::info!(
                                    "[QConnect] reclaiming the render we held before the drop (local_id={local_id})"
                                );
                                if let Err(err) = self.send_set_active_renderer(local_id).await {
                                    log::warn!(
                                        "[QConnect] reclaim set_active_renderer failed: {err}"
                                    );
                                }
                            }
                        }
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                    log::warn!("[QConnect] Transport event lagged by {skipped} messages");
                    // A Lagged drop may have eaten the SESSION_STATE carrying
                    // the session_uuid. Re-ask for queue state until the uuid is
                    // confirmed or the attempt budget is spent.
                    let session_uuid_known = {
                        let st = self.sync.lock().await;
                        st.session.session_uuid.is_some()
                    };
                    if should_reask_queue_state(
                        session_uuid_known,
                        lagged_reask_attempts,
                        QCONNECT_REASK_QUEUE_STATE_MAX_ATTEMPTS,
                    ) {
                        lagged_reask_attempts = lagged_reask_attempts.saturating_add(1);
                        if let Err(err) = self.ask_for_queue_state().await {
                            log::warn!("[QConnect] Lagged-recovery AskForQueueState failed: {err}");
                        }
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                    log::warn!("[QConnect/EventLoop] Transport channel closed, stopping");
                    break;
                }
            }
        }
        log::info!("[QConnect/EventLoop] Stopped");
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use async_trait::async_trait;
    use qconnect_core::QueueVersion;
    use qconnect_transport_ws::InMemoryWsTransport;

    use crate::session::{LocalIdentity, QconnectRendererInfo};
    use crate::QconnectRemoteSyncState;
    use serde_json::json;
    use tokio::sync::Mutex;

    use crate::{QconnectAppEvent, QconnectEventSink};

    #[test]
    fn a_volume_drag_is_acked_first_then_once_per_interval() {
        use super::{VolumeAck, VolumeAckThrottle};
        use std::time::{Duration, Instant};

        let interval = Duration::from_millis(250);
        let mut throttle = VolumeAckThrottle::new(interval);
        let t0 = Instant::now();
        assert_eq!(
            throttle.on_command(t0),
            VolumeAck::Now,
            "a lone tap is acked at once"
        );
        let at = |ms| t0 + Duration::from_millis(ms);
        assert_eq!(
            throttle.on_command(at(40)),
            VolumeAck::After(Duration::from_millis(210))
        );
        assert_eq!(throttle.on_command(at(80)), VolumeAck::AlreadyScheduled);
        throttle.on_flush(at(250));
        assert_eq!(
            throttle.on_command(at(300)),
            VolumeAck::After(Duration::from_millis(200)),
            "the interval runs from the flush"
        );
        throttle.on_flush(at(500));
        assert_eq!(
            throttle.on_command(at(900)),
            VolumeAck::Now,
            "a pause resets it"
        );
    }

    use super::{queue_hashes_diverge, setstate_report_queue_items, QconnectApp};
    use qconnect_core::{QConnectQueueState, QConnectRendererState};
    use qconnect_protocol::{
        QueueCommandType, QueueEventType, QueueServerEvent, RendererCommandType,
        RendererServerCommand,
    };
    use qconnect_transport_ws::WsTransportConfig;

    #[derive(Debug, Default, Clone)]
    struct TestSink {
        events: Arc<Mutex<Vec<QconnectAppEvent>>>,
    }

    impl TestSink {
        async fn snapshot(&self) -> Vec<QconnectAppEvent> {
            self.events.lock().await.clone()
        }
    }

    #[async_trait]
    impl QconnectEventSink for TestSink {
        async fn on_event(&self, event: QconnectAppEvent) {
            self.events.lock().await.push(event);
        }
    }

    fn test_config() -> WsTransportConfig {
        WsTransportConfig {
            endpoint_url: "wss://example.invalid/ws".to_string(),
            subscribe_channels: vec![vec![1, 2, 3]],
            ..Default::default()
        }
    }

    fn queue_item(queue_item_id: u64, track_id: u64) -> qconnect_core::QueueItem {
        qconnect_core::QueueItem {
            track_context_uuid: "ctx".to_string(),
            track_id,
            queue_item_id,
        }
    }

    fn queue_of(items: Vec<qconnect_core::QueueItem>) -> QConnectQueueState {
        QConnectQueueState {
            queue_items: items,
            ..Default::default()
        }
    }

    /// A SetState that names a track is answered with that track's item — the
    /// placeholder head of a fresh release normalized to 0, as every report
    /// names it — and the next track it named.
    #[test]
    fn a_setstate_naming_a_track_is_answered_with_its_queue_item() {
        let queue = queue_of(vec![
            queue_item(0, 101),
            queue_item(1, 102),
            queue_item(2, 103),
        ]);
        let renderer = QConnectRendererState {
            current_track: Some(queue_item(1, 102)),
            next_track: Some(queue_item(2, 103)),
            ..Default::default()
        };
        // What we last reported is the PREVIOUS track; the command wins.
        assert_eq!(
            setstate_report_queue_items(
                Some(&queue_item(1, 102)),
                &renderer,
                &queue,
                Some((0, Some(1)))
            ),
            (Some(1), Some(2), Some(102))
        );

        let fresh = queue_of(vec![
            queue_item(126_886_853, 126_886_853),
            queue_item(10, 123_452_387),
        ]);
        let head = queue_item(126_886_853, 126_886_853);
        assert_eq!(
            setstate_report_queue_items(
                Some(&head),
                &QConnectRendererState::default(),
                &fresh,
                None
            ),
            (Some(0), None, Some(126_886_853))
        );
    }

    /// A state-only SetState (pause, play) repeats what we last reported: the
    /// cached current track is the last thing the cloud ORDERED, which a
    /// gapless advance has since left behind.
    #[test]
    fn a_state_only_setstate_repeats_the_item_last_reported() {
        let queue = queue_of(vec![
            queue_item(0, 101),
            queue_item(1, 102),
            queue_item(2, 103),
        ]);
        let renderer = QConnectRendererState {
            current_track: Some(queue_item(0, 101)),
            next_track: Some(queue_item(1, 102)),
            ..Default::default()
        };
        assert_eq!(
            setstate_report_queue_items(None, &renderer, &queue, Some((2, None))),
            (Some(2), None, Some(103))
        );
        // An item from a queue that has since been replaced is not repeated.
        assert_eq!(
            setstate_report_queue_items(None, &renderer, &queue, Some((57, Some(58)))),
            (Some(0), Some(1), Some(101))
        );
        // Nothing reported yet: the cached current track.
        assert_eq!(
            setstate_report_queue_items(None, &renderer, &queue, None),
            (Some(0), Some(1), Some(101))
        );
    }

    /// Issue #20: a cleared queue holds nothing to name, whatever the cached
    /// renderer state still says.
    #[test]
    fn a_setstate_on_a_cleared_queue_names_no_item() {
        let renderer = QConnectRendererState {
            current_track: Some(queue_item(0, 101)),
            next_track: Some(queue_item(1, 102)),
            ..Default::default()
        };
        assert_eq!(
            setstate_report_queue_items(None, &renderer, &queue_of(Vec::new()), Some((0, Some(1)))),
            (None, None, None)
        );
    }

    async fn build_connected_app() -> (
        QconnectApp<InMemoryWsTransport, TestSink>,
        TestSink,
        Arc<InMemoryWsTransport>,
        tokio::sync::broadcast::Receiver<qconnect_transport_ws::TransportEvent>,
    ) {
        let transport = Arc::new(InMemoryWsTransport::new());
        let sink = TestSink::default();
        let app = QconnectApp::new(
            Arc::clone(&transport),
            Arc::new(sink.clone()),
            Arc::new(Mutex::new(QconnectRemoteSyncState::default())),
        );
        let events_rx = app.subscribe_transport_events();
        app.connect(test_config()).await.expect("connect");
        (app, sink, transport, events_rx)
    }

    fn renderer_info(renderer_id: i32, device_uuid: &str) -> QconnectRendererInfo {
        QconnectRendererInfo {
            renderer_id,
            device_uuid: Some(device_uuid.to_string()),
            friendly_name: None,
            brand: None,
            model: None,
            device_type: None,
            volume_remote_control: None,
        }
    }

    fn local_identity(device_uuid: &str) -> LocalIdentity {
        LocalIdentity {
            device_uuid: device_uuid.to_string(),
            ..Default::default()
        }
    }

    /// Seed a local(1) + peer(2) topology with the peer as the active renderer.
    async fn seed_local_and_active_peer(app: &QconnectApp<InMemoryWsTransport, TestSink>) {
        let handle = app.sync_handle();
        let mut state = handle.lock().await;
        state.session.local_renderer_id = Some(1);
        state.session.active_renderer_id = Some(2);
        state.session.renderers = vec![
            renderer_info(1, "local-uuid"),
            renderer_info(2, "peer-uuid"),
        ];
    }

    /// SESSION_STATE writes session topology under the sync lock and reports the
    /// post-lock work (loop mode + local-playback handoff) in the outcome.
    #[tokio::test]
    async fn apply_session_state_sets_topology_and_returns_outcome() {
        let (app, _sink, _transport, _rx) = build_connected_app().await;
        let outcome = app
            .apply_session_management_event(
                "MESSAGE_TYPE_SRVR_CTRL_SESSION_STATE",
                &json!({ "session_uuid": "sess-1", "active_renderer_id": 2, "loop_mode": 3 }),
                &local_identity("local-uuid"),
            )
            .await;
        assert!(outcome.sync_local_playback);
        assert_eq!(outcome.apply_loop_mode, Some(3));
        let handle = app.sync_handle();
        let state = handle.lock().await;
        assert_eq!(state.session.session_uuid.as_deref(), Some("sess-1"));
        assert_eq!(state.session.active_renderer_id, Some(2));
        assert_eq!(state.session_loop_mode, Some(3));
    }

    /// The cloud encodes "no active renderer" as `active_renderer_id: -1`. The
    /// capture must read it as idle — identical to the apply path's
    /// `normalize_active_renderer_id` — or a reconnect would never reclaim the
    /// slot it held: a raw parse mis-reads -1 as a peer holding it.
    #[tokio::test]
    async fn capture_takeover_treats_negative_active_renderer_as_none() {
        let (app, _sink, _transport, _rx) = build_connected_app().await;
        {
            let handle = app.sync_handle();
            let mut state = handle.lock().await;
            state.session.local_renderer_id = Some(8);
        }
        let input = app
            .capture_session_state_takeover_input(&json!({ "active_renderer_id": -1 }))
            .await;
        assert!(input.server_idle);
    }

    /// A real active peer (id >= 0, not us) is not idle, so a reconnect never
    /// takes the slot from it.
    #[tokio::test]
    async fn capture_takeover_treats_active_peer_as_other() {
        let (app, _sink, _transport, _rx) = build_connected_app().await;
        {
            let handle = app.sync_handle();
            let mut state = handle.lock().await;
            state.session.local_renderer_id = Some(8);
        }
        let input = app
            .capture_session_state_takeover_input(&json!({ "active_renderer_id": 5 }))
            .await;
        assert!(!input.server_idle);
    }

    /// A RENDERER_STATE_UPDATED for a PLAYING active peer arms the watchdog and
    /// reports the renderer for projection.
    #[tokio::test]
    async fn renderer_state_updated_arms_watchdog_for_playing_active_peer() {
        let (app, _sink, _transport, _rx) = build_connected_app().await;
        seed_local_and_active_peer(&app).await;
        let outcome = app
            .apply_session_management_event(
                "MESSAGE_TYPE_SRVR_CTRL_RENDERER_STATE_UPDATED",
                &json!({ "renderer_id": 2, "player_state": { "playing_state": 2 } }),
                &local_identity("local-uuid"),
            )
            .await;
        let (renderer_id, _generation) = outcome
            .watchdog_arm
            .expect("watchdog should arm for a playing active peer");
        assert_eq!(renderer_id, 2);
        assert_eq!(outcome.remote_projection_renderer_id, Some(2));
    }

    /// The full arm -> 12s silence -> fire path: emits RendererUnreachable and
    /// freezes the cached projection to UNKNOWN(0).
    #[tokio::test(start_paused = true)]
    async fn watchdog_fires_after_silence_and_freezes_projection() {
        let (app, sink, _transport, _rx) = build_connected_app().await;
        seed_local_and_active_peer(&app).await;
        let outcome = app
            .apply_session_management_event(
                "MESSAGE_TYPE_SRVR_CTRL_RENDERER_STATE_UPDATED",
                &json!({ "renderer_id": 2, "player_state": { "playing_state": 2 } }),
                &local_identity("local-uuid"),
            )
            .await;
        let (renderer_id, generation) = outcome.watchdog_arm.expect("arm");
        app.arm_renderer_watchdog(renderer_id, generation);

        tokio::task::yield_now().await;
        tokio::time::advance(std::time::Duration::from_millis(12_000 + 10)).await;
        tokio::task::yield_now().await;

        let events = sink.snapshot().await;
        assert!(
            events
                .iter()
                .any(|e| matches!(e, QconnectAppEvent::RendererUnreachable { renderer_id: 2 })),
            "expected RendererUnreachable for renderer 2"
        );
        let handle = app.sync_handle();
        let state = handle.lock().await;
        assert_eq!(
            state
                .session_renderer_states
                .get(&2)
                .and_then(|r| r.playing_state),
            Some(0),
            "frozen renderer playing_state must be UNKNOWN(0)"
        );
    }

    /// Atomicity regression: a stale-epoch watchdog must no-op. A subsequent
    /// non-playing update bumps the epoch (disarm) without arming a new task, so
    /// the first task wakes to a superseded generation and does NOT fire.
    #[tokio::test(start_paused = true)]
    async fn watchdog_disarmed_by_epoch_bump_does_not_fire() {
        let (app, sink, _transport, _rx) = build_connected_app().await;
        seed_local_and_active_peer(&app).await;
        let armed = app
            .apply_session_management_event(
                "MESSAGE_TYPE_SRVR_CTRL_RENDERER_STATE_UPDATED",
                &json!({ "renderer_id": 2, "player_state": { "playing_state": 2 } }),
                &local_identity("local-uuid"),
            )
            .await;
        let (renderer_id, generation) = armed.watchdog_arm.expect("arm");
        app.arm_renderer_watchdog(renderer_id, generation);

        // A paused update bumps the watchdog epoch and does NOT arm a new task.
        let disarm = app
            .apply_session_management_event(
                "MESSAGE_TYPE_SRVR_CTRL_RENDERER_STATE_UPDATED",
                &json!({ "renderer_id": 2, "player_state": { "playing_state": 3 } }),
                &local_identity("local-uuid"),
            )
            .await;
        assert!(disarm.watchdog_arm.is_none());

        tokio::task::yield_now().await;
        tokio::time::advance(std::time::Duration::from_millis(12_000 + 10)).await;
        tokio::task::yield_now().await;

        let events = sink.snapshot().await;
        assert!(
            !events
                .iter()
                .any(|e| matches!(e, QconnectAppEvent::RendererUnreachable { .. })),
            "stale-epoch watchdog must not fire after a disarming bump"
        );
    }

    /// ACTIVE_DISCONNECTED(status==2) for the active peer reports the
    /// disconnected renderer; freezing emits RendererDisconnected + UNKNOWN(0).
    #[tokio::test]
    async fn active_disconnected_reports_id_and_freeze_emits() {
        let (app, sink, _transport, _rx) = build_connected_app().await;
        seed_local_and_active_peer(&app).await;
        let outcome = app
            .apply_session_management_event(
                "MESSAGE_TYPE_SRVR_CTRL_RENDERER_STATE_UPDATED",
                &json!({ "renderer_id": 2, "status": 2, "player_state": { "playing_state": 2 } }),
                &local_identity("local-uuid"),
            )
            .await;
        assert_eq!(outcome.disconnected_renderer_id, Some(2));

        app.freeze_active_renderer_projection(
            2,
            QconnectAppEvent::RendererDisconnected { renderer_id: 2 },
        )
        .await;

        let events = sink.snapshot().await;
        assert!(events
            .iter()
            .any(|e| matches!(e, QconnectAppEvent::RendererDisconnected { renderer_id: 2 })));
        let handle = app.sync_handle();
        let state = handle.lock().await;
        assert_eq!(
            state
                .session_renderer_states
                .get(&2)
                .and_then(|r| r.playing_state),
            Some(0)
        );
    }

    #[tokio::test(start_paused = true)]
    async fn pending_timeout_triggers_resync() {
        let (app, sink, transport, _events_rx) = build_connected_app().await;
        let command = app
            .build_queue_command(
                QueueCommandType::CtrlSrvrQueueAddTracks,
                json!({"track_ids":[101]}),
            )
            .await;
        app.send_queue_command(command)
            .await
            .expect("send queue command");

        tokio::task::yield_now().await;
        tokio::time::advance(std::time::Duration::from_millis(
            QconnectApp::<InMemoryWsTransport, TestSink>::PENDING_ACTION_TIMEOUT_MS + 10,
        ))
        .await;
        tokio::task::yield_now().await;

        let events = sink.snapshot().await;
        assert!(events
            .iter()
            .any(|event| { matches!(event, QconnectAppEvent::PendingActionTimedOut { .. }) }));
        assert!(events
            .iter()
            .any(|event| matches!(event, QconnectAppEvent::QueueResyncTriggered)));

        let sent = transport.sent_messages().await;
        assert!(
            sent.len() >= 2,
            "expected original command plus ask-for-state resync"
        );
    }

    #[tokio::test]
    async fn concurrent_remote_event_cancels_pending_and_requests_resync() {
        let (app, sink, transport, _events_rx) = build_connected_app().await;
        let command = app
            .build_queue_command(
                QueueCommandType::CtrlSrvrQueueAddTracks,
                json!({"track_ids":[101]}),
            )
            .await;
        let pending_uuid = app
            .send_queue_command(command)
            .await
            .expect("send queue command");

        let remote_event = QueueServerEvent {
            event_type: QueueEventType::SrvrCtrlQueueTracksAdded,
            action_uuid: Some("0f892e1a-a2f4-4d18-82c6-31e8daf2ea0f".to_string()),
            queue_version: Some(QueueVersion::new(1, 1)),
            payload: json!({"tracks":[]}),
        };

        app.apply_server_event(remote_event)
            .await
            .expect("apply concurrent event");

        let events = sink.snapshot().await;
        assert!(events.iter().any(|event| {
            matches!(
                event,
                QconnectAppEvent::PendingActionCanceledByConcurrentRemoteEvent { pending_uuid: id, .. } if id == &pending_uuid
            )
        }));
        assert!(events
            .iter()
            .any(|event| matches!(event, QconnectAppEvent::QueueResyncTriggered)));

        let sent = transport.sent_messages().await;
        assert!(
            sent.len() >= 2,
            "expected original command plus ask-for-state resync"
        );
    }

    #[tokio::test]
    async fn shuffle_mode_set_requests_authoritative_queue_state() {
        let (app, sink, transport, _events_rx) = build_connected_app().await;

        app.apply_server_event(QueueServerEvent {
            event_type: QueueEventType::SrvrCtrlShuffleModeSet,
            action_uuid: Some("6f9f8d84-cd82-486f-a423-cd467117f39d".to_string()),
            queue_version: Some(QueueVersion::new(1, 2)),
            payload: json!({
                "shuffle_mode": true,
                "shuffle_seed": 123,
                "shuffle_pivot_queue_item_id": 0,
                "autoplay_reset": false,
                "autoplay_loading": false
            }),
        })
        .await
        .expect("apply shuffle-mode-set event");

        let events = sink.snapshot().await;
        assert!(events
            .iter()
            .any(|event| matches!(event, QconnectAppEvent::QueueUpdated(_))));
        assert!(events
            .iter()
            .any(|event| matches!(event, QconnectAppEvent::QueueResyncTriggered)));

        let sent = transport.sent_messages().await;
        assert!(
            !sent.is_empty(),
            "expected ask-for-state resync after shuffle"
        );
    }

    #[tokio::test]
    async fn reorder_event_requests_authoritative_queue_state() {
        let (app, sink, transport, _events_rx) = build_connected_app().await;

        app.apply_server_event(QueueServerEvent {
            event_type: QueueEventType::SrvrCtrlQueueTracksReordered,
            action_uuid: Some("a1b2c3d4-e5f6-7890-abcd-ef1234567890".to_string()),
            queue_version: Some(QueueVersion::new(2, 1)),
            payload: json!({
                "queue_item_ids": [3],
                "insert_after": 1,
                "autoplay_reset": false,
                "autoplay_loading": false
            }),
        })
        .await
        .expect("apply reorder event");

        let events = sink.snapshot().await;
        assert!(events
            .iter()
            .any(|event| matches!(event, QconnectAppEvent::QueueResyncTriggered)));

        let sent = transport.sent_messages().await;
        assert!(
            !sent.is_empty(),
            "expected ask-for-state resync after reorder"
        );
    }

    #[tokio::test]
    async fn remove_event_requests_authoritative_queue_state() {
        let (app, sink, transport, _events_rx) = build_connected_app().await;

        app.apply_server_event(QueueServerEvent {
            event_type: QueueEventType::SrvrCtrlQueueTracksRemoved,
            action_uuid: Some("b2c3d4e5-f6a7-8901-bcde-f12345678901".to_string()),
            queue_version: Some(QueueVersion::new(3, 1)),
            payload: json!({
                "queue_item_ids": [2],
                "autoplay_reset": false,
                "autoplay_loading": false
            }),
        })
        .await
        .expect("apply remove event");

        let events = sink.snapshot().await;
        assert!(events
            .iter()
            .any(|event| matches!(event, QconnectAppEvent::QueueResyncTriggered)));

        let sent = transport.sent_messages().await;
        assert!(
            !sent.is_empty(),
            "expected ask-for-state resync after remove"
        );
    }

    #[test]
    fn queue_hashes_diverge_is_inert_without_local_algorithm() {
        let queue = QConnectQueueState {
            last_server_queue_hash: Some(vec![9, 9, 9]),
            ..Default::default()
        };
        assert!(
            !queue_hashes_diverge(&queue),
            "divergence detection must stay inert until the local hash algorithm is known"
        );
    }

    #[tokio::test]
    async fn queue_state_event_surfaces_server_queue_hash() {
        let (app, _sink, _transport, _events_rx) = build_connected_app().await;

        app.apply_server_event(QueueServerEvent {
            event_type: QueueEventType::SrvrCtrlQueueState,
            action_uuid: None,
            queue_version: Some(QueueVersion::new(1, 0)),
            payload: json!({
                "tracks": [],
                "shuffle_mode": false,
                "autoplay_tracks": [],
                "server_queue_hash": [1, 2, 3, 4]
            }),
        })
        .await
        .expect("apply queue-state event");

        let snap = app.queue_state_snapshot().await;
        assert_eq!(
            snap.last_server_queue_hash.as_deref(),
            Some(&[1u8, 2, 3, 4][..])
        );
    }

    #[tokio::test]
    async fn inbound_playback_error_emits_playback_error_app_event() {
        use prost::Message as _;
        use qconnect_protocol::{
            ErrorType, PlaybackErrorMessage, QConnectMessage, QConnectMessages, QueueVersionRef,
        };
        use qconnect_transport_ws::TransportEvent;

        let (app, sink, _transport, _events_rx) = build_connected_app().await;

        let batch = QConnectMessages {
            messages_time: None,
            messages_id: None,
            messages: vec![QConnectMessage {
                message_type: Some(2), // PLAYBACK_ERROR
                playback_error: Some(PlaybackErrorMessage {
                    queue_version: Some(QueueVersionRef {
                        major: Some(4),
                        minor: Some(2),
                    }),
                    queue_item_id: Some(77),
                    error_type: Some(5), // NETWORK_ERROR
                }),
                ..Default::default()
            }],
        };

        app.handle_transport_event(TransportEvent::InboundPayloadBytes {
            cloud_message_type: 0,
            payload: batch.encode_to_vec(),
        })
        .await
        .expect("handle playback-error frame");

        let events = sink.snapshot().await;
        assert!(
            events.iter().any(|event| matches!(
                event,
                QconnectAppEvent::PlaybackError {
                    queue_item_id: 77,
                    error_type: ErrorType::NetworkError,
                    ..
                }
            )),
            "expected a PlaybackError app event for queue item 77 / NetworkError"
        );
    }

    #[tokio::test]
    async fn autoplay_growth_triggers_queue_state_resync() {
        let (app, sink, transport, _events_rx) = build_connected_app().await;

        app.apply_server_event(QueueServerEvent {
            event_type: QueueEventType::SrvrCtrlQueueTracksAddedFromAutoplay,
            action_uuid: None,
            queue_version: Some(QueueVersion::new(2, 0)),
            payload: json!({ "queue_item_ids": [101, 102] }),
        })
        .await
        .expect("apply autoplay-growth event");

        let events = sink.snapshot().await;
        assert!(
            events
                .iter()
                .any(|event| matches!(event, QconnectAppEvent::QueueResyncTriggered)),
            "autoplay growth must force an AskForQueueState resync"
        );

        let sent = transport.sent_messages().await;
        assert!(
            !sent.is_empty(),
            "expected ask-for-state resync after autoplay growth"
        );
    }

    #[tokio::test]
    async fn late_queue_error_for_concurrency_canceled_action_is_ignored() {
        let (app, sink, _, _events_rx) = build_connected_app().await;
        {
            let state = app.state_handle();
            let mut guard = state.lock().await;
            guard.concurrency_canceled_action_uuid =
                Some("85fa0dd6-7bd6-4b3c-8f43-b8ee22e65d5e".to_string());
        }

        let late_error = QueueServerEvent {
            event_type: QueueEventType::SrvrCtrlQueueErrorMessage,
            action_uuid: Some("85fa0dd6-7bd6-4b3c-8f43-b8ee22e65d5e".to_string()),
            queue_version: Some(QueueVersion::new(2, 1)),
            payload: json!({
                "error_code": "409",
                "error_message": "stale_queue_version"
            }),
        };

        app.apply_server_event(late_error)
            .await
            .expect("apply late queue error");

        let events = sink.snapshot().await;
        assert!(events.iter().any(|event| {
            matches!(
                event,
                QconnectAppEvent::QueueErrorIgnoredByConcurrency { action_uuid }
                if action_uuid == "85fa0dd6-7bd6-4b3c-8f43-b8ee22e65d5e"
            )
        }));
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, QconnectAppEvent::QueueUpdated(_))),
            "ignored late queue error should not mutate queue"
        );
    }

    #[tokio::test]
    async fn matching_session_management_event_completes_pending_action() {
        let (app, sink, _transport, _events_rx) = build_connected_app().await;
        let command = app
            .build_queue_command(
                QueueCommandType::CtrlSrvrSetActiveRenderer,
                json!({ "active_renderer_id": 1 }),
            )
            .await;
        let pending_uuid = app
            .send_queue_command(command)
            .await
            .expect("send set-active-renderer command");

        let matching_event = QueueServerEvent {
            event_type: QueueEventType::SrvrCtrlActiveRendererChanged,
            action_uuid: Some(pending_uuid.clone()),
            queue_version: Some(QueueVersion::new(1, 1)),
            payload: json!({ "active_renderer_id": 1 }),
        };

        app.apply_server_event(matching_event)
            .await
            .expect("apply active-renderer-changed event");

        let second_command = app
            .build_queue_command(
                QueueCommandType::CtrlSrvrQueueLoadTracks,
                json!({ "track_ids": [101, 102] }),
            )
            .await;

        app.send_queue_command(second_command)
            .await
            .expect("pending action should be cleared by matching session event");

        let events = sink.snapshot().await;
        assert!(events.iter().any(|event| {
            matches!(
                event,
                QconnectAppEvent::PendingActionCompleted { uuid } if uuid == &pending_uuid
            )
        }));
        assert!(events.iter().any(|event| {
            matches!(
                event,
                QconnectAppEvent::SessionManagementEvent { message_type, .. }
                if message_type == "MESSAGE_TYPE_SRVR_CTRL_ACTIVE_RENDERER_CHANGED"
            )
        }));
    }

    #[tokio::test]
    async fn active_renderer_changed_without_action_uuid_completes_matching_pending_action() {
        let (app, sink, _transport, _events_rx) = build_connected_app().await;
        let command = app
            .build_queue_command(
                QueueCommandType::CtrlSrvrSetActiveRenderer,
                json!({ "renderer_id": 16 }),
            )
            .await;
        let pending_uuid = app
            .send_queue_command(command)
            .await
            .expect("send set-active-renderer command");

        app.apply_server_event(QueueServerEvent {
            event_type: QueueEventType::SrvrCtrlActiveRendererChanged,
            action_uuid: None,
            queue_version: Some(QueueVersion::new(1, 1)),
            payload: json!({ "active_renderer_id": 16 }),
        })
        .await
        .expect("apply active-renderer-changed event without action uuid");

        let second_command = app
            .build_queue_command(
                QueueCommandType::CtrlSrvrQueueLoadTracks,
                json!({ "track_ids": [201, 202] }),
            )
            .await;

        app.send_queue_command(second_command)
            .await
            .expect("matching active-renderer change should clear pending action");

        let events = sink.snapshot().await;
        assert!(events.iter().any(|event| {
            matches!(
                event,
                QconnectAppEvent::PendingActionCompleted { uuid } if uuid == &pending_uuid
            )
        }));
    }

    #[tokio::test]
    async fn renderer_state_update_completes_transport_control_pending_without_action_uuid() {
        let (app, sink, _transport, _events_rx) = build_connected_app().await;
        let command = app
            .build_queue_command(
                QueueCommandType::CtrlSrvrSetPlayerState,
                json!({
                    "playing_state": 2,
                    "current_position": 0,
                    "current_queue_item": {
                        "queue_version": { "major": 1, "minor": 1 },
                        "id": 1
                    }
                }),
            )
            .await;
        let pending_uuid = app
            .send_queue_command(command)
            .await
            .expect("send set-player-state command");

        app.apply_server_event(QueueServerEvent {
            event_type: QueueEventType::SrvrCtrlRendererStateUpdated,
            action_uuid: None,
            queue_version: Some(QueueVersion::new(1, 1)),
            payload: json!({
                "renderer_id": 1,
                "status": 1,
                "player_state": {
                    "playing_state": 2,
                    "current_position": 1234,
                    "current_queue_item_id": 1
                }
            }),
        })
        .await
        .expect("apply renderer-state-updated event");

        let second_command = app
            .build_queue_command(
                QueueCommandType::CtrlSrvrSetPlayerState,
                json!({
                    "playing_state": 2,
                    "current_position": 0,
                    "current_queue_item": {
                        "queue_version": { "major": 1, "minor": 1 },
                        "id": 2
                    }
                }),
            )
            .await;

        app.send_queue_command(second_command)
            .await
            .expect("transport control pending should clear after renderer-state update");

        let events = sink.snapshot().await;
        assert!(events.iter().any(|event| {
            matches!(
                event,
                QconnectAppEvent::PendingActionCompleted { uuid } if uuid == &pending_uuid
            )
        }));
    }

    #[tokio::test]
    async fn loop_mode_set_without_action_uuid_completes_matching_pending_action() {
        let (app, sink, _transport, _events_rx) = build_connected_app().await;
        let command = app
            .build_queue_command(
                QueueCommandType::CtrlSrvrSetLoopMode,
                json!({ "loop_mode": 3 }),
            )
            .await;
        let pending_uuid = app
            .send_queue_command(command)
            .await
            .expect("send set-loop-mode command");

        app.apply_server_event(QueueServerEvent {
            event_type: QueueEventType::SrvrCtrlLoopModeSet,
            action_uuid: None,
            queue_version: Some(QueueVersion::new(1, 1)),
            payload: json!({ "loop_mode": 3 }),
        })
        .await
        .expect("apply loop-mode-set event without action uuid");

        let second_command = app
            .build_queue_command(
                QueueCommandType::CtrlSrvrSetLoopMode,
                json!({ "loop_mode": 2 }),
            )
            .await;

        app.send_queue_command(second_command)
            .await
            .expect("loop-mode-set event should clear pending action");

        let events = sink.snapshot().await;
        assert!(events.iter().any(|event| {
            matches!(
                event,
                QconnectAppEvent::PendingActionCompleted { uuid } if uuid == &pending_uuid
            )
        }));
        assert!(events.iter().any(|event| {
            matches!(
                event,
                QconnectAppEvent::SessionManagementEvent { message_type, .. }
                if message_type == "MESSAGE_TYPE_SRVR_CTRL_LOOP_MODE_SET"
            )
        }));
    }

    /// The renderer-level loop command can arrive before the session-level
    /// LOOP_MODE_SET. The session's mode must already read the new value by
    /// the time the host sees the engine change, or the host's local-repeat
    /// publish sends the session its own change back.
    #[tokio::test]
    async fn a_renderer_loop_command_is_the_sessions_loop_mode_at_once() {
        let (app, _sink, _transport, _events_rx) = build_connected_app().await;
        app.apply_renderer_server_command(RendererServerCommand {
            command_type: RendererCommandType::SrvrRndrSetLoopMode,
            payload: json!({ "loop_mode": 2 }),
        })
        .await
        .expect("apply set-loop-mode command");
        let handle = app.sync_handle();
        assert_eq!(handle.lock().await.session_loop_mode, Some(2));
    }

    #[tokio::test]
    async fn inbound_renderer_command_updates_renderer_state() {
        let (app, sink, transport, _events_rx) = build_connected_app().await;

        app.apply_renderer_server_command(RendererServerCommand {
            command_type: RendererCommandType::SrvrRndrSetState,
            payload: json!({
                "playing_state": 2,
                "current_position": 65321,
                "current_track": {
                    "track_context_uuid": "ctx-remote",
                    "track_id": 777001,
                    "queue_item_id": 991
                }
            }),
        })
        .await
        .expect("apply set-state command");

        app.apply_renderer_server_command(RendererServerCommand {
            command_type: RendererCommandType::SrvrRndrSetVolume,
            payload: json!({
                "volume": 52,
                "volume_delta": 3
            }),
        })
        .await
        .expect("apply set-volume command");

        let renderer = app.renderer_state_snapshot().await;
        assert_eq!(renderer.playing_state, Some(2));
        assert_eq!(renderer.current_position_ms, Some(65_321));
        assert_eq!(renderer.volume, Some(55));
        assert_eq!(renderer.volume_delta, Some(3));
        assert_eq!(
            renderer
                .current_track
                .as_ref()
                .map(|item| item.queue_item_id),
            Some(991)
        );

        let events = sink.snapshot().await;
        assert!(
            events
                .iter()
                .filter(|event| matches!(event, QconnectAppEvent::RendererUpdated(_)))
                .count()
                >= 2
        );
        assert!(events
            .iter()
            .any(|event| matches!(event, QconnectAppEvent::RendererCommandApplied { .. })));

        let sent = transport.sent_messages().await;
        assert!(sent
            .iter()
            .any(|msg| msg.message_type == "MESSAGE_TYPE_RNDR_SRVR_STATE_UPDATED"));
        assert!(sent
            .iter()
            .any(|msg| msg.message_type == "MESSAGE_TYPE_RNDR_SRVR_VOLUME_CHANGED"));

        let state_update = sent
            .iter()
            .find(|msg| msg.message_type == "MESSAGE_TYPE_RNDR_SRVR_STATE_UPDATED")
            .expect("state update report");
        // The item the command named, stated: left out it would read as item 0.
        assert_eq!(state_update.payload["current_queue_item_id"], 991);
        assert!(state_update
            .payload
            .get("next_queue_item_id")
            .expect("next_queue_item_id field")
            .is_null());
    }
}
