//! Daemon QConnect service facade + boot-step-12 entry point.
//!
//! Composes the glue (engine / sink / session / report / transport /
//! remote_stream) into a headless connect flow (build transport -> one shared
//! sync-state Mutex -> sink -> `QconnectApp::new` -> `set_app` -> `connect` ->
//! subscribe transport events BEFORE the spawn -> spawn `run_session_loop` ->
//! `bootstrap_remote_presence`). Lifecycle transitions
//! latch into `DaemonShared.qconnect` so `/api/status` stays diagnosable.
//!
//! `start()` mints the daemon's OWN device identity in the data root's
//! settings.toml, reads the persisted startup mode, and, when auto-connect is
//! on, spawns a connect-on-Ready task with the bounded [2s, 5s, 15s, 30s]
//! retry schedule. QConnect reads NOTHING from pibuz.toml — only the
//! `[qconnect]` section of the data root's settings.toml.

pub(crate) mod engine;
pub(crate) mod pairing;
pub(crate) mod publish;
pub(crate) mod remote_stream;
pub(crate) mod report;
pub(crate) mod session;
pub(crate) mod sink;
pub(crate) mod transport;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use qbz_app::shell::AppRuntime;
use qbz_models::CoreEvent;
use qconnect_app::{
    QconnectApp, QconnectAppEvent, QconnectEventSink, QconnectLifecycleState,
    QconnectRemoteSyncState, QconnectSessionState, SessionLoopHost,
};
use qconnect_transport_ws::{NativeWsTransport, WsTransportConfig};
use tokio::sync::{broadcast, Mutex};
use tokio::task::JoinHandle;

use crate::adapter::DaemonAdapter;
use crate::paths::ProfileRoots;
use crate::state::DaemonShared;

use self::engine::DaemonRendererEngine;
use self::session::{bootstrap_remote_presence, DaemonSessionLoopHost};
use self::sink::{DaemonEventSink, DaemonQconnectApp};

type Runtime = Arc<AppRuntime<DaemonAdapter>>;
type SharedState = Arc<std::sync::Mutex<DaemonShared>>;

/// The live QConnect runtime for one connected session (app + its config + the
/// spawned event loop + the shared sync accumulator).
pub(crate) struct DaemonQconnectRuntime {
    pub(crate) app: Arc<DaemonQconnectApp>,
    /// Re-latched by `bootstrap_after_reconnect` on a credential re-resolve;
    /// consumed by the full-reconnect path + status/endpoint reporting.
    pub(crate) config: WsTransportConfig,
    pub(crate) event_loop: JoinHandle<()>,
    pub(crate) sync_state: Arc<Mutex<QconnectRemoteSyncState>>,
    /// This session's volume policy, for the volume publish (publish.rs).
    pub volume_mode: engine::VolumeMode,
    /// The session's event sink, held so teardown can stop the queue fill-in
    /// it spawns.
    pub(crate) sink: Arc<DaemonEventSink>,
}

/// Connect-flow state. `pub(crate)` fields so `session::DaemonSessionLoopHost`
/// can gate lifecycle + re-latch the config + drop the runtime on
/// reconnect-exhausted.
#[derive(Default)]
pub(crate) struct DaemonQconnectInner {
    pub(crate) runtime: Option<DaemonQconnectRuntime>,
    /// Latched connect/loop error; surfaced by `pibuz status` QConnect block.
    pub(crate) last_error: Option<String>,
    pub(crate) lifecycle_state: QconnectLifecycleState,
    /// Last local queue ids this session pushed to the cloud (the publish.rs
    /// echo latch). Cleared on every connect.
    pub(crate) last_pushed_queue_ids: Option<Vec<u64>>,
}

/// The configured `qconnect.volume_mode` (unset or unknown -> `Software`).
fn volume_mode_at(root: &std::path::Path) -> engine::VolumeMode {
    engine::VolumeMode::from_kv(transport::load_volume_mode_at(root).as_deref())
}

/// Map a lifecycle state to the `/api/status` `qconnect.state` label + the
/// session-active flag, and latch it into `DaemonShared`.
fn latch_lifecycle_into_shared(shared: &SharedState, state: QconnectLifecycleState) {
    let (label, active) = match state {
        QconnectLifecycleState::Off => ("off", false),
        QconnectLifecycleState::Connecting => ("connecting", false),
        QconnectLifecycleState::Connected => ("connected", true),
        QconnectLifecycleState::Reconnecting => ("retrying", false),
        QconnectLifecycleState::Exhausted => ("exhausted", false),
    };
    if let Ok(mut s) = shared.lock() {
        s.qconnect.state = label.to_string();
        s.qconnect.session_active = active;
        if matches!(state, QconnectLifecycleState::Reconnecting) {
            s.qconnect.last_transport_reconnect = Some(unix_seconds_string());
        }
        // A live QConnect session (fresh connect OR post-reconnect
        // recovery) is a real network-reachable outcome — latch it true. The
        // reconnect-EXHAUSTED failure side latches false in
        // `session::DaemonSessionLoopHost::on_reconnect_exhausted` (it does
        // not route through this helper — see there).
        if matches!(state, QconnectLifecycleState::Connected) {
            s.set_network_online(true);
        }
        // Surface the transition on the CoreEvent bus (SSE, `pibuz watch`,
        // the event hook) alongside the /api/status latch.
        s.emit_qconnect_session_changed();
    }
}

fn unix_seconds_string() -> String {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs().to_string())
        .unwrap_or_else(|_| "0".to_string())
}

/// Dedup + gate a lifecycle transition: only emit while a runtime is alive and
/// the state actually changes; also latches it into `DaemonShared`.
pub(crate) async fn update_lifecycle_state_if_running(
    inner: &Arc<Mutex<DaemonQconnectInner>>,
    sink: &DaemonEventSink,
    shared: &SharedState,
    next: QconnectLifecycleState,
) {
    let mut guard = inner.lock().await;
    if guard.runtime.is_none() {
        return;
    }
    if guard.lifecycle_state == next {
        return;
    }
    guard.lifecycle_state = next;
    drop(guard);
    latch_lifecycle_into_shared(shared, next);
    sink.on_event(QconnectAppEvent::LifecycleChanged { state: next })
        .await;
}

/// Wait out a session teardown, if one is parked. Awaited through `&mut`, so a
/// caller cancelled here leaves the handle in the slot for the next one.
async fn join_teardown(slot: &mut Option<JoinHandle<()>>) {
    if let Some(task) = slot.as_mut() {
        let _ = task.await;
    }
    *slot = None;
}

/// Stop one session: everything `disconnect_locked` used to do inline after
/// taking the runtime out of `inner`. Runs as its own task (see there).
async fn tear_down(runtime: DaemonQconnectRuntime, inner: Arc<Mutex<DaemonQconnectInner>>) {
    // Disarm any in-flight liveness watchdog + clear the session topology
    // BEFORE aborting the loop, so a late event can't resurrect a stale
    // active-renderer state.
    {
        let mut state = runtime.sync_state.lock().await;
        state.watchdog_generation = state.watchdog_generation.wrapping_add(1);
        state.session = QconnectSessionState::default();
        state.session_renderer_states.clear();
    }
    if let Err(err) = runtime.app.disconnect().await {
        let mut guard = inner.lock().await;
        guard.last_error = Some(format!("qconnect disconnect failed: {err}"));
    }
    runtime.event_loop.abort();
    let _ = runtime.event_loop.await;
    // After the loop, which is what starts fill-ins: none can begin once
    // this one is stopped.
    runtime.sink.stop_queue_fill_in().await;
}

/// The headless QConnect connect service.
pub(crate) struct DaemonQconnectService {
    inner: Arc<Mutex<DaemonQconnectInner>>,
    runtime: Runtime,
    shared: SharedState,
    data_root: PathBuf,
    custom_device_name: Arc<tokio::sync::RwLock<Option<String>>>,
    /// Tokens handed over by a Qobuz app via the local pairing surface
    /// (pairing.rs). `connect()` prefers a live entry over `/qws/createToken`.
    pairing_store: pairing::PairingStore,
    /// Serializes connect/disconnect state transitions. Without it a pairing
    /// takeover's `disconnect()` against an in-flight `connect()` (e.g. the
    /// auto-connect watcher mid-handshake) lets the slower connect install its
    /// runtime LAST — leaking the newer session's event loop + WS connection
    /// and stranding the handed-over token.
    ops: Mutex<()>,
    /// The latest pairing-takeover task (pairing.rs POST handler). Tracked so
    /// a newer handoff aborts the previous takeover and `shutdown()` can abort
    /// it before the final disconnect (#521: it clones this service's
    /// `Arc<AppRuntime>` and must not resurrect a session past shutdown).
    takeover_task: std::sync::Mutex<Option<JoinHandle<()>>>,
    /// One-shot latch: the next deferred renderer join claims the active slot
    /// (is_active=true). Armed by a handoff takeover — the handoff IS the
    /// user's output selection and no SET_ACTIVE_RENDERER follows it (official
    /// receivers join active after a handoff; qobuz-proxy parity). Never armed
    /// otherwise: an ordinary join stays available and does not steal the
    /// render.
    handoff_join_pending: Arc<std::sync::atomic::AtomicBool>,
    /// Which track is still filling its buffer — written by the renderer
    /// engine, read by the report scheduler so the controller is told
    /// BUFFERING instead of being shown a healthy buffer over silence.
    buffering: Arc<engine::BufferingLatch>,
    /// Report-tick wakeup, shared with the engine so a load reports at once.
    report_notify: Arc<tokio::sync::Notify>,
    /// A load refused with a 401: written by each session's renderer engine,
    /// answered by the pairing refresh heartbeat (pairing.rs). Service-level,
    /// like `report_notify`, so it outlives the sessions that report into it.
    pub(crate) auth_suspect: Arc<pairing::AuthSuspect>,
    /// A session teardown in flight (see `disconnect_locked`).
    teardown: Mutex<Option<JoinHandle<()>>>,
    /// Set first thing in `QconnectHandle::shutdown`: no new session may start
    /// after it. The control API is joined only AFTER Connect shuts down, so
    /// a settings reload landing in between would otherwise connect a session
    /// nothing tears down (#521).
    shutting_down: std::sync::atomic::AtomicBool,
}

impl DaemonQconnectService {
    /// Establish the QConnect session. Gated on an initialized API client (the
    /// qws/createToken discovery needs it). Idempotent: a second call while a
    /// runtime is alive (or a connect is in flight) is a no-op.
    pub(crate) async fn connect(&self) -> Result<(), String> {
        let _ops = self.ops.lock().await;
        self.connect_locked().await
    }

    async fn connect_locked(&self) -> Result<(), String> {
        if self.shutting_down.load(std::sync::atomic::Ordering::SeqCst) {
            return Err("the daemon is shutting down".to_string());
        }
        if !self.runtime.core().is_api_initialized().await {
            return Err("Qobuz API is not initialized; cannot start Qobuz Connect".to_string());
        }

        // Claim the connect slot ATOMICALLY before the transport-config await, so
        // two concurrent connect()s can't both build a runtime. A live runtime OR
        // an in-flight `Connecting` both short-circuit to a no-op.
        {
            let mut guard = self.inner.lock().await;
            if guard.runtime.is_some()
                || guard.lifecycle_state == QconnectLifecycleState::Connecting
            {
                log::info!(
                    "[QConnect] connect() called while already {:?}; no-op",
                    guard.lifecycle_state
                );
                return Ok(());
            }
            guard.lifecycle_state = QconnectLifecycleState::Connecting;
            guard.last_error = None;
        }
        latch_lifecycle_into_shared(&self.shared, QconnectLifecycleState::Connecting);

        // A live locally-paired credential (pairing.rs handoff) wins over the
        // account-bound `/qws/createToken` discovery: it carries the CASTER's
        // session, which is the whole point of the pairing surface.
        let config = match pairing::valid_ws_tokens(&self.pairing_store) {
            Some(tokens) => {
                log::info!("[QConnect] connecting with locally paired credentials");
                pairing::transport_config_from(&tokens)
            }
            None => match transport::resolve_transport_config(&self.runtime).await {
                Ok(config) => config,
                Err(err) => {
                    let mut guard = self.inner.lock().await;
                    if guard.runtime.is_none() {
                        guard.lifecycle_state = QconnectLifecycleState::Off;
                    }
                    drop(guard);
                    latch_lifecycle_into_shared(&self.shared, QconnectLifecycleState::Off);
                    return Err(err);
                }
            },
        };

        let transport = Arc::new(NativeWsTransport::new());
        let sync_state = Arc::new(Mutex::new(QconnectRemoteSyncState::default()));
        // Resolve the volume policy from settings.toml at connect, so a later
        // `settings set` is picked up on the next connect. Unset/unknown ->
        // Software.
        let volume_mode = volume_mode_at(&self.data_root);
        let engine = DaemonRendererEngine::new(
            Arc::clone(&self.runtime),
            volume_mode,
            Arc::clone(&self.buffering),
            Arc::clone(&self.report_notify),
            Arc::clone(&self.shared),
            Arc::clone(&self.auth_suspect),
        );
        let sink = Arc::new(DaemonEventSink::new(
            engine,
            Arc::clone(&sync_state),
            Arc::clone(&self.shared),
        ));
        let app = Arc::new(QconnectApp::new(
            Arc::clone(&transport),
            Arc::clone(&sink),
            Arc::clone(&sync_state),
        ));
        // Wire the owning app into the sink so it can emit reports + drive
        // session-apply.
        sink.set_app(&app);

        if let Err(err) = app.connect(config.clone()).await {
            let mut guard = self.inner.lock().await;
            guard.lifecycle_state = QconnectLifecycleState::Off;
            let msg = format!("qconnect transport connect failed: {err}");
            guard.last_error = Some(msg.clone());
            drop(guard);
            latch_lifecycle_into_shared(&self.shared, QconnectLifecycleState::Off);
            return Err(msg);
        }

        // If locked volume mode, pin the player to 100% (1.0)
        // at connect time. Corrects Rodio backends (PipeWire/Pulse), where the
        // Player default is 0.75 rather than 1.0.
        //
        // This USED to be described as a harmless no-op on ALSA-direct with
        // hw_volume=false, and it is not: that branch stores a software gain for
        // the writer thread now (`PlaybackEngine::set_volume`) instead of doing
        // nothing, so unity here is load-bearing rather than decorative. The
        // matching guard is in `session::deferred_renderer_join`, which must not
        // undo this pin with `qconnect.initial_volume`.
        if volume_mode == engine::VolumeMode::Locked {
            if let Err(err) = self.runtime.core().set_volume(1.0) {
                log::warn!("[QConnect] failed to pin volume to 100% at connect: {err}");
            }
        }
        // `External` keeps the level off the samples and the mixer. Set on
        // EVERY connect, not only when external, so switching back to another
        // mode (a settings change picked up here) hands the level back to the
        // player instead of leaving it at unity.
        if let Err(err) = self
            .runtime
            .core()
            .player()
            .set_volume_external(volume_mode.is_external())
        {
            log::warn!("[QConnect] failed to set the external-volume flag at connect: {err}");
        }

        // Subscribe to transport events SYNCHRONOUSLY here — after connect()
        // returns and BEFORE the spawn / any further await — so the receiver is
        // live before the WS handshake emits Connected / Subscribed /
        // SessionEstablished / SESSION_STATE. tokio broadcast has no replay; a
        // receiver created inside the spawned loop would race + drop those.
        let transport_rx = app.subscribe_transport_events();
        let idle_retry_active = config.reconnect_idle_retry_ms > 0;
        let host: Arc<dyn SessionLoopHost> = Arc::new(DaemonSessionLoopHost {
            app: Arc::clone(&app),
            sync_state: Arc::clone(&sync_state),
            inner: Arc::clone(&self.inner),
            sink: Arc::clone(&sink),
            runtime: Arc::clone(&self.runtime),
            shared: Arc::clone(&self.shared),
            volume_mode, // join-time volume report honors the mode
            // Resolved at connect like the mode above, so a `settings set` is
            // picked up on the next connect.
            initial_volume: transport::load_initial_volume_at(&self.data_root),
            pairing_store: Arc::clone(&self.pairing_store),
            handoff_join_pending: Arc::clone(&self.handoff_join_pending),
        });
        let app_for_loop = Arc::clone(&app);
        let event_loop = tokio::spawn(async move {
            app_for_loop
                .run_session_loop(host, transport_rx, idle_retry_active)
                .await;
        });

        let runtime_app = Arc::clone(&app);
        {
            let mut guard = self.inner.lock().await;
            guard.last_error = None;
            guard.last_pushed_queue_ids = None; // fresh session: re-arm the publish echo latch
            guard.runtime = Some(DaemonQconnectRuntime {
                app,
                config,
                event_loop,
                sync_state,
                volume_mode,
                sink,
            });
        }

        let custom_name = self.custom_device_name.read().await.clone();
        if let Err(err) = bootstrap_remote_presence(&runtime_app, custom_name.clone()).await {
            let _ = self.disconnect().await;
            let mut guard = self.inner.lock().await;
            guard.last_error = Some(format!("qconnect bootstrap failed: {err}"));
            return Err(format!("qconnect bootstrap failed: {err}"));
        }

        // Reflect the resolved device name in `/api/status`.
        let effective_name = transport::resolve_qconnect_friendly_name(custom_name.as_deref());
        if let Ok(mut s) = self.shared.lock() {
            s.qconnect.device_name = effective_name;
        }

        Ok(())
    }

    /// Tear the QConnect session down. Always forces Off. Aborts AND joins the
    /// event loop so its `Arc<AppRuntime>` clone drops before the daemon's
    /// shutdown releases the audio device (#521 ordering).
    pub(crate) async fn disconnect(&self) -> Result<(), String> {
        let _ops = self.ops.lock().await;
        self.disconnect_locked().await
    }

    /// Cancel-safe: the teardown itself runs in its own task, parked in
    /// `self.teardown` before anything awaits it. Aborting the caller (a
    /// superseded takeover, the refresh heartbeat at shutdown) used to drop
    /// the detached session runtime mid-teardown — and with it the event
    /// loop's JoinHandle, unaborted, so the loop ran on holding
    /// `Arc<AppRuntime>` and the final disconnect found nothing to stop
    /// (#521). Now an abandoned teardown keeps running, and the next
    /// disconnect — at the latest, shutdown's final one — joins it.
    async fn disconnect_locked(&self) -> Result<(), String> {
        let mut teardown = self.teardown.lock().await;
        join_teardown(&mut teardown).await;
        let runtime = {
            let mut guard = self.inner.lock().await;
            guard.lifecycle_state = QconnectLifecycleState::Off;
            guard.runtime.take()
        };
        if let Some(runtime) = runtime {
            // Parked synchronously, in the same step that took the runtime:
            // there is no await between them for a cancellation to land on.
            *teardown = Some(tokio::spawn(tear_down(runtime, Arc::clone(&self.inner))));
            join_teardown(&mut teardown).await;
        }

        if let Ok(mut s) = self.shared.lock() {
            s.latch_qconnect_session_down("off");
            s.emit_qconnect_session_changed();
        }
        Ok(())
    }

    /// `POST /api/settings/reload`: re-cache the device-name override from
    /// settings.toml so the NEXT `connect()` (whenever that happens) uses
    /// whatever `settings set qconnect.device_name` most recently
    /// wrote — a rename applies on the next connection. Does NOT force
    /// a reconnect by itself (a rename alone must not bounce an active
    /// session).
    async fn refresh_device_name(&self, root: &std::path::Path) {
        let name = transport::load_device_name_at(root);
        *self.custom_device_name.write().await = name;
    }

    /// Shared handle onto the pairing-token store (pairing.rs is the writer,
    /// the connect/reconnect paths are the readers).
    pub(crate) fn pairing_store(&self) -> pairing::PairingStore {
        Arc::clone(&self.pairing_store)
    }

    /// The bundle app id for `get-connect-info`, when the API client exists.
    pub(crate) async fn current_app_id(&self) -> Option<String> {
        let client = self.runtime.core().client().read().await.clone()?;
        client.app_id().await.ok()
    }

    /// Handoff takeover: force-drop whatever session is live, then connect —
    /// which now picks up the freshly stored pairing tokens. Holds the ops
    /// lock across BOTH steps so an in-flight connect (auto-connect watcher,
    /// an earlier takeover) finishes and gets torn down first, and nothing can
    /// interleave between our disconnect and connect.
    pub(crate) async fn reconnect_for_pairing(&self) -> Result<(), String> {
        let _ops = self.ops.lock().await;
        // The API client may still be missing after an offline-tolerant boot
        // (no-op when initialized), and the handed-over jwt_api is the
        // client's credential (stream URLs via `Authorization: Bearer`).
        let _ = self.runtime.core().try_init_api().await;
        if let Some(tokens) = pairing::valid_ws_tokens(&self.pairing_store) {
            if let Some(client) = self.runtime.core().client().read().await.clone() {
                client.set_bearer_api_token(tokens.api_jwt.clone()).await;
                // The credential is in use from HERE: a 401 on a load that
                // started earlier went out with the previous one.
                pairing::mark_api_in_use(&self.pairing_store, &tokens);
            }
        }
        let _ = self.disconnect_locked().await;
        // Arm AFTER the disconnect (which tears down the previous session
        // loop) and BEFORE the connect that will consume it on its deferred
        // renderer join.
        self.handoff_join_pending
            .store(true, std::sync::atomic::Ordering::SeqCst);
        self.connect_locked().await?;
        // A fresh credential is what an auth latch from `retire_dead_pairing`
        // was asking for; once it has connected, that latch is history.
        if let Ok(mut s) = self.shared.lock() {
            s.last_errors.auth = None;
        }
        Ok(())
    }

    /// The handed-over api credential is dead: expired, or refused by Qobuz
    /// when renewing it (pairing.rs refresh heartbeat). Nothing this device
    /// holds can get it back, so stop pretending. Without this the WS session
    /// stays up on a connection opened while the token was good, the
    /// controller keeps showing this device as connected, and every play is a
    /// stream-URL 401 (2026-11-07).
    ///
    /// Drops the credential, the Bearer and the session, and latches the
    /// reason as `last_errors.auth`. The device is left exactly where a fresh
    /// boot leaves it: off, advertised on mDNS, waiting for the app to hand
    /// it a session when someone picks it again.
    ///
    /// A no-op if the store no longer holds `snapshot`'s handoff: a newer one
    /// landed while this one was found dead, and it owns everything now.
    pub(crate) async fn retire_dead_pairing(
        &self,
        snapshot: &pairing::PairingTokens,
        reason: &str,
    ) {
        // Under the ops lock, like the operator disconnect: a takeover that
        // starts after the check below queues behind us and reconnects with
        // its own credential once we are done.
        let _ops = self.ops.lock().await;
        if !pairing::clear_if_same_handoff(&self.pairing_store, snapshot) {
            return;
        }
        if let Some(client) = self.runtime.core().client().read().await.clone() {
            client.set_bearer_api_token(None).await;
        }
        let message = format!("{reason}; pick this device in the Qobuz app again to reconnect");
        log::warn!("[QConnect/Pairing] {message}; dropping the session");
        if let Ok(mut s) = self.shared.lock() {
            s.last_errors.auth = Some(message);
        }
        let _ = self.disconnect_locked().await;
    }

    /// Track the latest takeover task, aborting the previous one (a newer
    /// handoff always wins). Returns nothing; the handle is consumed by
    /// [`Self::abort_takeover_task`] at shutdown.
    pub(crate) fn replace_takeover_task(&self, task: JoinHandle<()>) {
        if let Ok(mut guard) = self.takeover_task.lock() {
            if let Some(prev) = guard.replace(task) {
                prev.abort();
            }
        }
    }

    /// Abort any in-flight takeover so it cannot resurrect a session after
    /// shutdown's final disconnect (#521 ordering).
    fn abort_takeover_task(&self) {
        if let Some(task) = self.take_takeover_task() {
            task.abort();
        }
    }

    fn take_takeover_task(&self) -> Option<JoinHandle<()>> {
        self.takeover_task
            .lock()
            .ok()
            .and_then(|mut guard| guard.take())
    }

    /// Wait until the API client is up and a usable credential exists, then
    /// attempt `connect()` with the bounded [2s, 5s, 15s, 30s] retry schedule.
    /// Each `connect()` re-resolves the transport config internally, so a
    /// transient network failure can clear on a later attempt.
    ///
    /// The wait used to require a logged-in ACCOUNT. With the account path gone
    /// that could never hold, so this task slept forever and auto-connect only
    /// ever happened as a side effect of a pairing handoff.
    ///
    /// Simply dropping the condition is wrong in the other direction. Without a
    /// credential `connect()` falls through to `/qws/createToken` discovery,
    /// which is account-bound and answers "requires authenticated user" — five
    /// times, at WARN, on every boot of a perfectly healthy renderer, flapping
    /// the lifecycle Off → Connecting → Off five times on the way. moOde's
    /// renderer script watches those transitions. So gate on there being
    /// something to connect WITH: a live handed-over pairing token, or an
    /// explicit endpoint from the environment. A renderer that has not been
    /// cast to has neither, and the right behaviour there is to sit quietly on
    /// the pairing listener and wait.
    async fn connect_on_ready(self: Arc<Self>) {
        while !self.runtime.core().is_api_initialized().await {
            tokio::time::sleep(Duration::from_millis(500)).await;
        }

        let paired = pairing::valid_ws_tokens(&self.pairing_store).is_some();
        let explicit_endpoint = std::env::var("QBZ_QCONNECT_WS_ENDPOINT")
            .ok()
            .is_some_and(|v| !v.trim().is_empty());
        if !paired && !explicit_endpoint {
            log::info!(
                "[QConnect] auto-connect: no handed-over credential yet — \
                 waiting on the pairing listener to be cast to"
            );
            return;
        }

        let schedule: [u64; 4] = [2_000, 5_000, 15_000, 30_000];
        for attempt in 0..=schedule.len() {
            match self.connect().await {
                Ok(()) => {
                    log::info!("[QConnect] auto-connect succeeded");
                    return;
                }
                Err(err) => {
                    log::warn!(
                        "[QConnect] auto-connect attempt {} failed: {err}",
                        attempt + 1
                    );
                }
            }
            match schedule.get(attempt) {
                Some(delay_ms) => tokio::time::sleep(Duration::from_millis(*delay_ms)).await,
                None => {
                    log::warn!(
                        "[QConnect] auto-connect gave up for this session after {} attempts",
                        attempt + 1
                    );
                    return;
                }
            }
        }
    }
}

/// Owner handle held by the daemon boot for the process lifetime. Drives runtime
/// enable/disable and the ordered shutdown.
pub(crate) struct QconnectHandle {
    service: Arc<DaemonQconnectService>,
    watcher: Option<JoinHandle<()>>,
    /// The local pairing surface (mDNS + /streamcore listener). Shut down FIRST
    /// so no handoff can land while the session is being torn down, and joined
    /// so its `Arc<DaemonQconnectService>` clone drops before `drop(booted)`.
    pairing: Option<pairing::PairingHandle>,
    /// The report-tick scheduler task. Held so shutdown can abort+join it
    /// (it clones `Arc<AppRuntime>`, so it must drop before `drop(booted)` per the
    /// #521 clock-release ordering, exactly like the watcher).
    report_task: Option<JoinHandle<()>>,
    /// The queue-publish subscriber (publish.rs). Same #521 ordering contract as
    /// `report_task` — it clones `Arc<AppRuntime>` + the qconnect inner.
    publish_task: Option<JoinHandle<()>>,
    /// The volume-publish subscriber (publish.rs). Same #521 contract.
    volume_publish_task: Option<JoinHandle<()>>,
    /// The pairing token-refresh heartbeat (pairing.rs). Same #521 contract.
    refresh_task: Option<JoinHandle<()>>,
}

/// A `Clone`-able, `Send + Sync` handle onto the running
/// [`DaemonQconnectService`] — what the reload route reaches through
/// `ApiState.qconnect_control` (`Arc<std::sync::OnceLock<QconnectControl>>`,
/// populated by `QconnectHandle::control()` right after `start()` returns).
/// `connect`/`disconnect` are already idempotent on the service (a no-op when
/// already in the target state), so the reload path can call either
/// unconditionally without checking current status first.
#[derive(Clone)]
pub(crate) struct QconnectControl(Arc<DaemonQconnectService>);

impl QconnectControl {
    /// The context the session's queue holds `track_id` under — the
    /// `track_context_uuid` a play report files the play against. `None` with
    /// no session, or when the queue does not hold the track.
    pub(crate) async fn track_context_uuid(&self, track_id: u64) -> Option<String> {
        let app = {
            let guard = self.0.inner.lock().await;
            Arc::clone(&guard.runtime.as_ref()?.app)
        };
        let queue = app.queue_state_snapshot().await;
        queue
            .queue_items
            .iter()
            .chain(queue.autoplay_items.iter())
            .find(|item| item.track_id == track_id)
            .map(|item| item.track_context_uuid.clone())
            .filter(|uuid| !uuid.is_empty())
    }

    pub(crate) async fn connect(&self) -> Result<(), String> {
        self.0.connect().await
    }

    pub(crate) async fn disconnect(&self) -> Result<(), String> {
        // Operator intent (`startup_mode` set to off): drop any handed-over
        // pairing credentials, so a later enable does not silently re-join
        // the last LAN caster's session. Abort any in-flight takeover FIRST
        // and do the clearing under the ops lock — otherwise a takeover that
        // already read the tokens re-installs the caster's Bearer right after
        // we cleared it.
        // The internal disconnect() must NOT clear anything —
        // reconnect_for_pairing depends on the token surviving its own
        // disconnect step.
        self.0.abort_takeover_task();
        let _ops = self.0.ops.lock().await;
        self.0
            .handoff_join_pending
            .store(false, std::sync::atomic::Ordering::SeqCst);
        if let Ok(mut guard) = self.0.pairing_store.lock() {
            *guard = None;
        }
        if let Some(client) = self.0.runtime.core().client().read().await.clone() {
            client.set_bearer_api_token(None).await;
        }
        self.0.disconnect_locked().await
    }

    /// Re-cache the device-name override from settings.toml (see
    /// [`DaemonQconnectService::refresh_device_name`] — applies on the NEXT
    /// connect, never forces a reconnect for a rename alone).
    pub(crate) async fn refresh_device_name(&self, root: &std::path::Path) {
        self.0.refresh_device_name(root).await;
    }
}

impl QconnectHandle {
    /// A cheap, `Clone`-able handle onto the running service — what
    /// `daemon.rs`'s `POST /api/settings/reload` route holds (via an
    /// `Arc<OnceLock<QconnectControl>>` populated right after `start()`
    /// returns, since QConnect boots AFTER the HTTP server: boot steps 11/12).
    /// Carries none of the `JoinHandle`s `QconnectHandle` owns — those stay
    /// daemon-shutdown-only.
    pub(crate) fn control(&self) -> QconnectControl {
        QconnectControl(Arc::clone(&self.service))
    }

    /// Shutdown step 1: stop the auto-connect watcher and disconnect the
    /// session BEFORE the daemon stops playback. Aborts + joins the watcher and
    /// the event loop so every `Arc<AppRuntime>` clone this handle owns drops
    /// ahead of `drop(booted)` (the #521 clock-release ordering).
    pub(crate) async fn shutdown(&mut self) {
        // Stop the pairing surface FIRST (no new handoffs), then kill any
        // in-flight takeover, so nothing can resurrect a session after the
        // final disconnect below. The listener join is a blocking call and the
        // pairing thread may itself be parked in `Handle::block_on`, so move
        // the join off this worker (multi-thread runtime; see main.rs).
        self.service
            .shutting_down
            .store(true, std::sync::atomic::Ordering::SeqCst);
        if let Some(mut pairing) = self.pairing.take() {
            tokio::task::block_in_place(move || pairing.shutdown());
        }
        // The takeover, the auto-connect watcher and the refresh heartbeat all
        // run connect/disconnect under the ops lock. A teardown they abandon
        // is joined by the final disconnect below (`disconnect_locked`), but a
        // connect aborted mid-way can still strand the event loop it spawned
        // before installing it. So take the ops lock first: each of them is
        // then either finished or parked on the lock, where an abort cancels
        // it cleanly. Bounded, so a connect stuck on a dead network cannot
        // hold up moOde's stop indefinitely; past that the aborts go ahead
        // unguarded.
        let ops = tokio::time::timeout(SHUTDOWN_OPS_WAIT, self.service.ops.lock())
            .await
            .ok();
        if ops.is_none() {
            log::warn!(
                "[QConnect] shutdown: a connect/disconnect is still running after {} s; \
                 stopping its tasks anyway",
                SHUTDOWN_OPS_WAIT.as_secs()
            );
        }
        if let Some(takeover) = self.service.take_takeover_task() {
            takeover.abort();
            let _ = takeover.await;
        }
        if let Some(watcher) = self.watcher.take() {
            watcher.abort();
            let _ = watcher.await;
        }
        if let Some(refresh_task) = self.refresh_task.take() {
            refresh_task.abort();
            let _ = refresh_task.await;
        }
        drop(ops);
        // Stop the report scheduler too, so its `Arc<AppRuntime>` clone drops
        // ahead of `drop(booted)`.
        if let Some(report_task) = self.report_task.take() {
            report_task.abort();
            let _ = report_task.await;
        }
        // Same for the queue-publish subscriber (publish.rs).
        if let Some(publish_task) = self.publish_task.take() {
            publish_task.abort();
            let _ = publish_task.await;
        }
        // And the volume-publish subscriber.
        if let Some(volume_publish_task) = self.volume_publish_task.take() {
            volume_publish_task.abort();
            let _ = volume_publish_task.await;
        }
        let _ = self.service.disconnect().await;
    }
}

/// How long shutdown waits for an in-flight connect/disconnect to finish
/// before stopping the tasks that run them (see `QconnectHandle::shutdown`).
const SHUTDOWN_OPS_WAIT: Duration = Duration::from_secs(5);

/// Boot step 12: wire QConnect. Mints the daemon's OWN device identity in the
/// data root's settings.toml, decides auto-connect from the persisted startup
/// mode (`QconnectStartupMode::auto_connects`), latches the initial status,
/// and, when enabled, spawns the connect-on-Ready retry task.
pub(crate) fn start(
    runtime: Runtime,
    shared: SharedState,
    roots: &ProfileRoots,
    report_notify: Arc<tokio::sync::Notify>,
    core_events: broadcast::Receiver<CoreEvent>,
) -> QconnectHandle {
    // Point device identity, the Connect settings and the quality cap (the cast
    // path reads `playback.quality`) at the daemon root.
    let settings_root = roots.data.clone();
    transport::init_data_root(settings_root.clone());

    // Effective startup decision (Ready-state only), from `qconnect.startup_mode`. `remember_last`
    // resolves to off.
    let mode = transport::load_startup_mode_at(&settings_root);
    let should_auto_connect = mode.auto_connects();
    let custom_name = transport::load_device_name_at(&settings_root);
    let effective_name = transport::resolve_qconnect_friendly_name(custom_name.as_deref());

    // Latch the initial status so `/api/status` reflects the config before Ready.
    if let Ok(mut s) = shared.lock() {
        s.qconnect.enabled = should_auto_connect;
        s.qconnect.device_name = effective_name.clone();
        s.qconnect.state = "off".to_string();
        s.qconnect.session_active = false;
    }

    // `external` from boot, not only from the first successful connect: until
    // then — or for good, with Connect off or unreachable — the player's
    // default level (0.75) would reach the samples, and the jump to unity when
    // the connect lands would be heard mid-track. `connect_locked` sets it
    // again per connect, which is what picks up a changed setting.
    let boot_volume_mode = volume_mode_at(&settings_root);
    if let Err(err) = runtime
        .core()
        .player()
        .set_volume_external(boot_volume_mode.is_external())
    {
        log::warn!("[QConnect] failed to set the external-volume flag at boot: {err}");
    }

    let service = Arc::new(DaemonQconnectService {
        inner: Arc::new(Mutex::new(DaemonQconnectInner::default())),
        runtime,
        shared,
        data_root: settings_root.clone(),
        custom_device_name: Arc::new(tokio::sync::RwLock::new(custom_name)),
        pairing_store: Arc::new(std::sync::Mutex::new(None)),
        ops: Mutex::new(()),
        takeover_task: std::sync::Mutex::new(None),
        handoff_join_pending: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        buffering: Arc::new(engine::BufferingLatch::default()),
        report_notify: Arc::clone(&report_notify),
        auth_suspect: Arc::new(pairing::AuthSuspect::default()),
        teardown: Mutex::new(None),
        shutting_down: std::sync::atomic::AtomicBool::new(false),
    });

    // Local pairing surface (`qconnect.pairing` = on|off, default on; port
    // from `qconnect.pairing_port`). Fail-open on error: the account-bound
    // cloud path above is independent of it, so a bind conflict must not
    // take the daemon down.
    let (pairing, refresh_task, pairing_port) =
        if transport::load_pairing_enabled_at(&settings_root) {
            let port = transport::load_pairing_port_at(&settings_root);
            match pairing::spawn(
                port,
                &effective_name,
                Arc::clone(&service),
                tokio::runtime::Handle::current(),
            ) {
                Ok(handle) => {
                    let refresh = pairing::spawn_token_refresh(Arc::clone(&service));
                    (Some(handle), Some(refresh), Some(port))
                }
                Err(err) => {
                    log::warn!("[QConnect/Pairing] disabled for this run: {err}");
                    (None, None, None)
                }
            }
        } else {
            log::info!("[QConnect/Pairing] disabled by settings (pairing = off)");
            (None, None, None)
        };
    // Reflect the pairing surface in `/api/status` (static for the process
    // lifetime — the listener is boot-time-only). `pairing_port` is the port
    // the listener actually BOUND, never a re-read of the setting (a settings
    // set racing the boot window must not make status report a port nothing
    // listens on).
    if let Ok(mut s) = service.shared.lock() {
        s.qconnect.pairing = pairing.is_some();
        s.qconnect.pairing_port = pairing_port;
    }

    let watcher = if should_auto_connect {
        log::info!(
            "[QConnect] auto-connect enabled (startup mode = {}); waiting for Ready",
            mode.as_str()
        );
        let svc = Arc::clone(&service);
        Some(tokio::spawn(async move { svc.connect_on_ready().await }))
    } else {
        log::info!(
            "[QConnect] auto-connect disabled (startup mode = {})",
            mode.as_str()
        );
        None
    };

    // Spawn the report-tick scheduler. It runs for the daemon
    // lifetime, waking on the driver's ReportEdge signal (via `report_notify`)
    // and its own ~2 s floor, and reports on the LIVE session (a no-op until a
    // connect installs a runtime).
    let scheduler_inner = Arc::clone(&service.inner);
    let scheduler_runtime = Arc::clone(&service.runtime);
    let scheduler_buffering = Arc::clone(&service.buffering);
    let scheduler_shared = Arc::clone(&service.shared);
    let report_task = Some(tokio::spawn(async move {
        report::run_report_scheduler(
            report_notify,
            scheduler_inner,
            scheduler_runtime,
            scheduler_buffering,
            scheduler_shared,
        )
        .await;
    }));

    // Queue-publish subscriber (publish.rs): debounced CoreEvent::QueueUpdated ->
    // push the local queue to the cloud when it changed. Runs for the daemon
    // lifetime; a no-op until a connect installs a runtime (and gated to
    // active-local-renderer sessions inside the publish body).
    // Volume-publish subscriber (publish.rs): a volume changed HERE (the API)
    // reaches the controller's slider. Same lifetime and gates.
    let volume_publish_task = Some(publish::spawn_volume_cloud_publish(
        Arc::clone(&service.inner),
        Arc::clone(&service.runtime),
        Arc::clone(&service.shared),
        core_events.resubscribe(),
    ));
    let publish_task = Some(publish::spawn_queue_cloud_publish(
        Arc::clone(&service.inner),
        Arc::clone(&service.runtime),
        core_events,
    ));

    QconnectHandle {
        service,
        watcher,
        pairing,
        report_task,
        publish_task,
        volume_publish_task,
        refresh_task,
    }
}

#[cfg(test)]
mod volume_mode_tests {
    use super::{engine::VolumeMode, transport, volume_mode_at};

    /// What boot and every connect resolve the player's external-volume flag
    /// from: the value `pibuz settings set qconnect.volume_mode` stored.
    #[test]
    fn the_stored_mode_is_what_boot_and_connect_resolve() {
        let root =
            std::env::temp_dir().join(format!("pibuz_volume_mode_at_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        assert_eq!(volume_mode_at(&root), VolumeMode::Software, "unset");
        transport::save_volume_mode_at(&root, "external").unwrap();
        assert_eq!(volume_mode_at(&root), VolumeMode::External);
        transport::save_volume_mode_at(&root, "locked").unwrap();
        assert_eq!(volume_mode_at(&root), VolumeMode::Locked);
        let _ = std::fs::remove_dir_all(&root);
    }
}
