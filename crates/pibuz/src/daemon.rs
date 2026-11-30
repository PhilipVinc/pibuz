// crates/pibuz/src/daemon.rs — the `pibuz run` boot sequence, in numbered steps
// whose order matters, and the ordered graceful shutdown.
use std::sync::{Arc, Mutex};

use qbz_app::playback_driver::{self, DriverDeps};
use qbz_app::settings::daemon_prefs;
use qbz_app::shell::AppRuntime;
use qbz_models::CoreEvent;
use tokio::sync::broadcast;

use crate::adapter::DaemonAdapter;
use crate::config::PibuzConfig;
use crate::lock::{InstanceLock, LockError};
use crate::paths::ProfileRoots;
use crate::state::DaemonShared;

/// The composed runtime handoff produced by [`boot`]: [`run`] spawns the
/// playback driver on `runtime` + `shared`, serves `bus` over HTTP/SSE and
/// wires QConnect to all three. Held alive by [`run`] through the signal park
/// so the core stays up.
pub(crate) struct BootedRuntime {
    pub(crate) runtime: Arc<AppRuntime<DaemonAdapter>>,
    pub(crate) shared: Arc<Mutex<DaemonShared>>,
    pub(crate) bus: broadcast::Sender<CoreEvent>,
}

/// `pibuz run` — boot the daemon in the foreground, park on signals, shut down
/// gracefully. Returns the process exit code (0 = clean shutdown). `warns` are
/// the unknown-key warnings surfaced by [`PibuzConfig::load`] in `main`.
pub(crate) async fn run(
    roots: ProfileRoots,
    cfg: PibuzConfig,
    warns: Vec<String>,
) -> Result<i32, String> {
    // 1. argv parse happened in main().
    //
    // 2. instance lock on the DATA ROOT, taken BEFORE any port bind: it, not
    //    the port, protects the one-device_uuid / one-settings.toml-writer
    //    invariants. A second daemon on the same root is diagnosed → exit 3.
    //
    //    And before LOGGING, because installing the logger rotates `pibuz.log`
    //    to `pibuz.log.prev`: a second start that is about to be refused used to
    //    rotate the LIVE daemon's log out from under it — the live process kept
    //    writing into `.prev` through its descriptor, and the previous run's
    //    log was gone. moOde starts the daemon twice in quick succession after
    //    a watchdog restart, so on a Pi this destroyed the one log that showed
    //    why the watchdog had fired. The refusal prints to stderr, which is all
    //    it ever needed.
    let _lock = InstanceLock::acquire(&roots.data).map_err(diagnose_lock)?;
    // 3. logging, into the XDG state folder (see `paths::log_file`):
    qbz_log::install(&cfg.log.level, Some(crate::paths::log_file(&roots)));
    // The folders pibuz used before it kept everything in its own; see
    // `paths::clear_legacy_folders`. After the logger, so it can say so.
    crate::paths::clear_legacy_folders(&roots);
    crate::paths::clear_stale_data_logs(&roots);
    // …including libasound's, which otherwise writes straight to stderr. It
    // used to be installed only by `BackendManager::create_backend`, i.e. not
    // until something played — so every libasound message before the first
    // track landed in moOde's log raw, with no timestamp and no level, next to
    // lines that have both. Installing it here puts them all in one stream.
    // Idempotent (`Once`), so the later call stays a no-op.
    #[cfg(target_os = "linux")]
    qbz_audio::alsa_error_handler::install_once();
    // 4. config: surface unknown-key warnings (they never abort).
    for w in &warns {
        log::warn!("[config] unknown key: {w}");
    }
    // 5. port bind + foreign-occupant diagnosis — STATELESS, so it runs BEFORE
    //    stores (6) and runtime composition (7). On a bind conflict the
    //    occupant is probed with GET /api/ping: a pibuz answer means a stale
    //    foreign root (the lock said this root was free), anything else the
    //    "another process" copy. The socket is bound here but not served
    //    until step 11 — connections queue in the listen backlog through boot.
    let bind_addr = resolve_bind_addr(&cfg)?;
    let bound = match crate::api::bind(bind_addr) {
        Ok(b) => b,
        Err(crate::api::BindError::AddrInUse(addr)) => return Err(diagnose_port_conflict(addr)),
        Err(crate::api::BindError::Other(msg)) => {
            return Err(format!(
                "error: could not bind the control API on {bind_addr}: {msg}\n  → check [server] bind/port in ~/.config/pibuz/pibuz.toml"
            ));
        }
    };
    if !bind_addr.ip().is_loopback() {
        // The default bind is 0.0.0.0 — LAN-first posture (Sonos/Chromecast
        // parity), not a misconfiguration. One INFO line, not a stderr
        // warning; loopback binds stay silent.
        log::info!(
            "{}",
            crate::cli::copy::lan_posture_note(&bind_addr.to_string())
        );
    }

    // 6.-9. compose the daemon-root stores and the runtime.
    let booted = boot(&roots, &cfg, warns.len()).await?;

    // Attach the CoreEvent bus to the shared state so the qconnect lifecycle
    // latches can publish `QconnectSessionChanged` (SSE + the event hook).
    if let Ok(mut s) = booted.shared.lock() {
        s.bus = Some(booted.bus.clone());
    }

    // 10. playback driver. Spawn the 450 ms headless orchestrator on the
    //     booted runtime + shared state. It runs safely regardless of auth: with
    //     no session the queue is empty and each tick is a near-no-op. The
    //     streaming quality is resolved from daemon_prefs through
    //     `quality_from_key`, the one key contract every quality read shares,
    //     so hi-res never silently downgrades.
    let prefs = daemon_prefs::load_at(&roots.data);
    let quality = playback_driver::quality_from_key(&prefs.streaming_quality);
    // A live-updatable cell, not a value captured once — `settings/reload`
    // re-reads `daemon_prefs` and writes here so the driver's OWN auto-advance
    // (gapless prefetch, natural-end advance) picks up a `playback.quality`
    // change without a restart. Manual play/next/prev already re-read
    // `daemon_prefs` fresh every call (api/playback.rs::resolve_quality); this
    // cell is what makes the BACKGROUND driver loop equally live.
    let quality_cell = Arc::new(std::sync::Mutex::new(quality));
    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    // The driver's `ReportEdge` action pulses this Notify; the
    // QConnect report scheduler (step 12) waits on it. Created BEFORE the driver
    // so `on_edge` can capture it, and shared with `qconnect::start`.
    let report_notify = Arc::new(tokio::sync::Notify::new());
    // The same edge, pulsed onto a SECOND Notify for the events bridge:
    // two subscribers on one Notify would race for the single stored permit.
    // It lives in `DaemonShared` so `crate::mute::change` can pulse it after
    // every volume or mute change, whoever made it.
    let edge_notify = booted
        .shared
        .lock()
        .map(|s| Arc::clone(&s.events_edge))
        .map_err(|_| "daemon state lock poisoned".to_string())?;
    let deps = build_driver_deps(
        quality_cell.clone(),
        booted.shared.clone(),
        report_notify.clone(),
        edge_notify.clone(),
        booted.bus.clone(),
    );
    let driver = tokio::spawn(playback_driver::run_driver(
        booted.runtime.clone(),
        deps,
        shutdown_rx,
    ));

    // 10c½. Events bridge: translate the driver's transition edges into the
    //       playback CoreEvents the bus consumers above (and SSE, and the event
    //       hook below) are written for — TrackStarted / PlaybackStateChanged /
    //       PositionUpdated / VolumeChanged. Holds only a Weak<AppRuntime>
    //       upgraded per wake, but is still aborted+joined ahead of
    //       `drop(booted)` so a mid-wake strong Arc can't outlive the ordering.
    // `crate::mute::change` pulses the same edge after a volume change
    // (`DaemonShared::events_edge`).
    let events_bridge = crate::events_bridge::spawn(
        &booted.runtime,
        booted.shared.clone(),
        booted.bus.clone(),
        edge_notify,
    );

    // 10c¾. Event hook: fork `hooks.script` (or `QBZD_HOOK`) once per
    //       forwarded bus event with QBZ_* variables in its environment — push
    //       integration for headless boxes (moOde-style renderer coordination).
    //       Holds no Arc<AppRuntime>; aborted for a clean shutdown.
    let hooks = match crate::hooks::script(&roots) {
        Some(path) => {
            log::info!(
                "[hooks] running {} on daemon events (hooks.script)",
                path.display()
            );
            Some(crate::hooks::spawn(path, booted.bus.subscribe()))
        }
        None => None,
    };

    // 11. HTTP serve on the already-bound socket. `ApiState` carries a
    //     second audio store (a path; every read goes to the file) for the status
    //     audio block, the tokio handle for the async queue read, and the opt-in
    //     [server] token (None = open).
    let api_audio = qbz_audio::settings::AudioSettingsStore::new_at(&roots.data)
        .map_err(|e| format!("error: could not open the audio settings store for the API: {e}"))?;
    // The reload handler's "did a routing-critical field change" diff
    // needs a starting point — seed it from what's on disk right now (the same
    // settings the Player was constructed with at step 6/7).
    let initial_audio_settings = api_audio.get_settings().unwrap_or_default();
    // The running QConnect service is not constructed until step 12 (AFTER
    // the API starts serving) — this cell lets the reload route reach it
    // anyway: empty until `qconnect::start` below populates it, harmlessly
    // no-op'd by the reload handler in the vanishingly small window before
    // that.
    let qconnect_control: Arc<std::sync::OnceLock<crate::qconnect::QconnectControl>> =
        Arc::new(std::sync::OnceLock::new());
    // 11a. Play reports (issue #21): `reportStreamingStart` / `EndJson` for
    //      every track this process streams. Reads the session's queue for the
    //      play's context through the same cell. Holds only a Weak<AppRuntime>
    //      upgraded per tick, but the cell's `QconnectControl` holds a strong
    //      one, so it is shut down ahead of `drop(booted)` (#521).
    let stream_reports = crate::stream_reports::spawn(&booted.runtime, qconnect_control.clone());
    let api = crate::api::serve(
        bound,
        crate::api::ApiState {
            runtime: booted.runtime.clone(),
            shared: booted.shared.clone(),
            bus: booted.bus.clone(),
            roots: roots.clone(),
            token: cfg.server.token.filter(|t| !t.trim().is_empty()),
            bind: bind_addr.to_string(),
            rt: tokio::runtime::Handle::current(),
            audio: api_audio,
            devices: std::sync::Mutex::new(crate::api::DeviceCache::default()),
            audio_snapshot: std::sync::Mutex::new(initial_audio_settings),
            quality: quality_cell.clone(),
            qconnect_control: qconnect_control.clone(),
        },
    );
    log::info!("control API listening on {bind_addr}");

    // 12. QConnect: mint the daemon's OWN device identity in the data root's
    //     settings.toml, decide auto-connect from the persisted startup mode
    //     (`settings set qconnect.startup_mode`), and — when
    //     enabled — connect-on-Ready with the bounded retry schedule. Reads
    //     NOTHING from pibuz.toml. Held to shut the session down ahead of
    //     playback (shutdown step 1); it also clones `Arc<AppRuntime>`, so it
    //     must drop before `drop(booted)` (the #521 ordering).
    let mut qconnect = crate::qconnect::start(
        booted.runtime.clone(),
        booted.shared.clone(),
        &roots,
        report_notify,
        booted.bus.subscribe(),
    );
    // Publish the reload route's handle onto the running service now that
    // it exists (`connect`/`disconnect`/device-name refresh — see
    // `qconnect::QconnectControl`).
    let _ = qconnect_control.set(qconnect.control());

    // 13. park on SIGTERM/SIGINT. NO startup audio "hygiene": both candidate
    //     fns are verified no-ops from a fresh process; do not re-add them.
    wait_for_signal().await;

    // ── Shutdown (ordered). Step 1: disconnect the QConnect session (and
    //    stop its auto-connect watcher) BEFORE playback is stopped, then drop the
    //    handle so its Arc<AppRuntime> clone is released ahead of `drop(booted)`.
    qconnect.shutdown().await;
    drop(qconnect);
    // Step 2: stop the playback driver. It holds an Arc<AppRuntime> clone, so its
    //    task must finish (dropping that Arc) before `drop(booted)` can release
    //    the audio device ahead of the #521 pair. Signal, then join.
    let _ = shutdown_tx.send(true);
    if let Err(e) = driver.await {
        log::warn!("driver task join failed: {e:?}");
    }
    // Stop the events bridge BEFORE `drop(booted)`: it upgrades its Weak to a
    // strong Arc<AppRuntime> for the span of each wake (#521 ordering).
    events_bridge.abort();
    let _ = events_bridge.await;
    stream_reports.shutdown().await;
    // Stop the event-hook dispatcher (holds no Arc<AppRuntime>; order-free).
    if let Some(hooks) = hooks {
        hooks.abort();
        let _ = hooks.await;
    }

    // Stop the API thread and JOIN it: its `ApiState` holds an `Arc<AppRuntime>`
    // clone, which must drop before `drop(booted)` releases the audio device
    // ahead of the #521 pair — the same ordering constraint as the driver and
    // auth-retry tasks.
    api.shutdown();
    // The reload route's OnceLock handle also clones `QconnectControl`, which
    // holds an `Arc<AppRuntime>` (via `DaemonQconnectService.runtime`) — drop
    // it before `drop(booted)` too, same #521 ordering as the driver and
    // auth-retry tasks above.
    drop(qconnect_control);
    // Release the audio device by dropping the runtime (its Player) BEFORE the
    // #521 pair.
    drop(booted);
    //    THE #521 PAIR runs unconditionally on Linux: a forced PipeWire clock
    //    left set would pin the whole system's sample rate after the process
    //    dies.
    //    Both calls self-gate to no-ops when QBZ forced nothing.
    #[cfg(target_os = "linux")]
    {
        qbz_audio::alsa_backend::resume_suspended_sink();
        qbz_audio::pipewire_backend::PipeWireBackend::reset_pipewire_clock();
    }

    Ok(0) // instance lock released on drop of `_lock`
}

/// Steps 6-9 of the boot: open the daemon-root stores and compose the runtime.
async fn boot(
    roots: &ProfileRoots,
    cfg: &PibuzConfig,
    warn_count: usize,
) -> Result<BootedRuntime, String> {
    // 6.+7. stores + runtime composition. `with_audio_settings` takes the
    // settings the caller already opened, so everything routes through the
    // daemon roots rather than any global path.
    let store = qbz_audio::settings::AudioSettingsStore::new_at(&roots.data)?;
    let settings = store.get_settings()?;
    let (adapter, _rx) = DaemonAdapter::new();
    let bus = adapter.sender();
    let runtime = Arc::new(AppRuntime::with_audio_settings(
        adapter,
        settings.output_device.clone(),
        settings,
        // The loudness cache too: it used to be the one store that resolved its
        // own path (`dirs::data_dir()/qbz`), which put the daemon's cache in the
        // DESKTOP app's directory and ignored `--profile`.
        Some(roots.data.clone()),
        // The disk cache (L2), likewise: `~/.cache/qbz/playback` before.
        Some(roots.cache.clone()),
    ));
    // And the Qobuz web-bundle tokens, read during `init` below.
    qbz_qobuz::bundle::set_cache_dir(roots.cache.clone());

    // Offline-tolerant: a network failure here still leaves a locally
    // usable core; a missing DAC is likewise non-fatal (Player starts deviceless
    // and retries with backoff — never the spotifyd #1097 crash-exit).
    if let Err(e) = runtime.init().await {
        log::warn!("core init did not complete (continuing offline-tolerant): {e}");
    }

    let shared = new_shared(cfg);
    if let Ok(mut s) = shared.lock() {
        s.startup_warnings = warn_count as u32;
    }

    // 8. No credential restore: this daemon has no account path. A Qobuz
    //    Connect handoff supplies its own `jwt_api` streaming credential
    //    (see qconnect/pairing.rs), so there is nothing on disk to restore
    //    and nothing to retry — the renderer simply waits to be cast to.
    Ok(BootedRuntime {
        runtime,
        shared,
        bus,
    })
}

/// Assemble the driver's host side channels: the streaming-quality resolver and
/// the daemon-shared latching / tick-timestamping hooks. `on_edge` pulses the
/// QConnect report `Notify` so the report scheduler reports on the same
/// transition/periodic edges the driver detects — and, on a second `Notify`,
/// the events bridge (10c½) that publishes those edges to the bus.
fn build_driver_deps(
    quality_cell: Arc<std::sync::Mutex<qbz_models::Quality>>,
    shared: Arc<Mutex<DaemonShared>>,
    report_notify: Arc<tokio::sync::Notify>,
    edge_notify: Arc<tokio::sync::Notify>,
    bus: tokio::sync::broadcast::Sender<qbz_models::CoreEvent>,
) -> DriverDeps {
    let latch_shared = shared.clone();
    let rest_shared = shared.clone();
    let tick_shared = shared;
    let report_notify_latch = report_notify.clone();
    let edge_notify_latch = edge_notify.clone();
    DriverDeps {
        quality: Arc::new(move || {
            quality_cell
                .lock()
                .map(|q| *q)
                .unwrap_or(qbz_models::Quality::UltraHiRes)
        }),
        // Signal the report scheduler on every ReportEdge. `notify_one`
        // stores a single permit if the scheduler is mid-report, so no edge is
        // lost and rapid edges coalesce into one report.
        on_edge: Arc::new(move || {
            report_notify.notify_one();
            edge_notify.notify_one();
        }),
        on_latch: Arc::new(move |category, message| {
            if let Ok(mut s) = latch_shared.lock() {
                match category {
                    "stream" => s.last_errors.stream = Some(message.clone()),
                    "transport" => s.last_errors.transport = Some(message.clone()),
                    "auth" => s.last_errors.auth = Some(message.clone()),
                    _ => {}
                }
            }
            // Surface stream failures on the bus too, so `/api/events` and the
            // event hook see them live (e.g. a busy ALSA device at play time)
            // instead of only the polled /api/status error latch.
            if category == "stream" {
                let _ = bus.send(qbz_models::CoreEvent::PlaybackError {
                    track_id: 0,
                    message,
                });
                // And tell the controller. A failure that leaves `is_playing`
                // where it was produces no driver edge — a Resume that fails
                // while the renderer's own echo already said PLAYING goes
                // false -> false — and the report floor skips a renderer that
                // is not playing, so the phone went on showing "playing" over
                // silence (issue #2, on the resume path).
                report_notify_latch.notify_one();
                edge_notify_latch.notify_one();
            }
        }),
        on_tick: Arc::new(move || {
            if let Ok(mut s) = tick_shared.lock() {
                s.driver_last_tick = Some(std::time::Instant::now());
            }
        }),
        on_queue_finished: Arc::new(move || {
            if let Ok(mut s) = rest_shared.lock() {
                s.queue_at_rest = true;
            }
        }),
    }
}

/// Fresh shared state.
fn new_shared(cfg: &PibuzConfig) -> Arc<Mutex<DaemonShared>> {
    let _ = cfg; // reserved: nothing in the config seeds shared state yet.
    Arc::new(Mutex::new(DaemonShared::new()))
}

/// Resolve `[server] bind:port` to a `SocketAddr`. A malformed value
/// is a fatal boot error that names the fix (exit 1).
fn resolve_bind_addr(cfg: &PibuzConfig) -> Result<std::net::SocketAddr, String> {
    use std::net::ToSocketAddrs;
    let hostport = format!("{}:{}", cfg.server.bind, cfg.server.port);
    hostport
        .to_socket_addrs()
        .map_err(|e| {
            format!("error: invalid [server] bind/port '{hostport}': {e}\n  → set a valid ip and port in ~/.config/pibuz/pibuz.toml")
        })?
        .next()
        .ok_or_else(|| {
            format!("error: [server] '{hostport}' resolved to no address\n  → set a valid ip and port in ~/.config/pibuz/pibuz.toml")
        })
}

/// The step-5 bind-conflict diagnosis: a pibuz occupant on a
/// different data root vs. an unrelated process on the port.
fn diagnose_port_conflict(addr: std::net::SocketAddr) -> String {
    if crate::api::probe_is_pibuz(addr) {
        crate::cli::copy::foreign_pibuz(&addr.to_string())
    } else {
        crate::cli::copy::port_in_use(addr.port())
    }
}

/// Render an [`InstanceLock`] failure. For the already-running case this prints
/// the frozen exit-3 error voice and exits 3 directly — the new
/// process must never clobber the running one. An I/O failure returns a String
/// that propagates to a generic exit 1.
fn diagnose_lock(e: LockError) -> String {
    match e {
        LockError::AlreadyRunning(pid) => {
            let who = pid
                .map(|p| format!("(pid {p})"))
                .unwrap_or_else(|| "(pid unknown)".to_string());
            eprintln!("error: pibuz is already running {who}");
            eprintln!("  → stop it first:  systemctl --user stop pibuz");
            eprintln!("  → or inspect it:  systemctl --user status pibuz");
            std::process::exit(3);
        }
        LockError::Io(msg) => {
            format!("error: could not take the instance lock: {msg}\n  → check permissions on the data root")
        }
    }
}

/// Park until SIGTERM or SIGINT. A second signal after this returns lets the
/// default handler take over → immediate exit.
async fn wait_for_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        match (
            signal(SignalKind::terminate()),
            signal(SignalKind::interrupt()),
        ) {
            (Ok(mut term), Ok(mut int)) => {
                tokio::select! {
                    _ = term.recv() => log::info!("SIGTERM received — shutting down"),
                    _ = int.recv()  => log::info!("SIGINT received — shutting down"),
                }
            }
            _ => {
                // Fall back to Ctrl-C if the SIGTERM handler could not install.
                let _ = tokio::signal::ctrl_c().await;
                log::info!("Ctrl-C received — shutting down");
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
        log::info!("Ctrl-C received — shutting down");
    }
}

// =============================== settings reload ===============================
// `POST /api/settings/reload` (`crate::api::settings::reload` is the thin HTTP
// wrapper) re-reads every engine setting and applies what changed: audio
// (routing-critical -> `Player::reinit_device`, the rest ->
// `Player::reload_settings`), the daemon's own streaming-quality cell (the
// driver's background auto-advance), the `[qconnect]` section (device-name
// cache + connect/disconnect reconciliation). Never re-reads `pibuz.toml`
// (process config is boot-only). Response = the post-reload `/api/status` body,
// composed by the caller — zero new shapes (the reinit/reload narrative is
// composed CLIENT-side from the CLI's own copy of the Apply-ladder
// classification, never carried on the wire).

/// The single entry point the HTTP route calls. The three domains are
/// independent of each other.
pub(crate) async fn reload(state: &crate::api::ApiState) {
    reload_audio(state);
    reload_quality(state);
    reload_qconnect(state).await;
}

/// Re-read the audio settings and apply them to the live `Player`. A struct
/// refresh (`reload_settings`) always happens; the output device is ADDITIONALLY
/// reinitialized only when a routing-critical field actually changed since the
/// last reload.
pub(crate) fn reload_audio(state: &crate::api::ApiState) {
    let fresh = match state.audio.get_settings() {
        Ok(s) => s,
        Err(e) => {
            log::warn!("[reload] could not re-read audio settings: {e}");
            return;
        }
    };
    let player = state.runtime.core().player();
    if let Err(e) = player.reload_settings(fresh.clone()) {
        log::warn!("[reload] player.reload_settings failed: {e}");
    }
    let needs_reinit = state
        .audio_snapshot
        .lock()
        .map(|old| audio_routing_changed(&old, &fresh))
        .unwrap_or(false);
    if needs_reinit {
        log::info!(
            "[reload] routing-critical audio field changed — reinitializing the output device"
        );
        if let Err(e) = player.reinit_device(fresh.output_device.clone()) {
            log::warn!("[reload] player.reinit_device failed: {e}");
        }
    }
    if let Ok(mut snap) = state.audio_snapshot.lock() {
        *snap = fresh;
    }
}

/// The Reinit-class field set: backend, device, ALSA plugin, exclusive mode,
/// DAC passthrough, hardware volume, lock-output (`skip_sink_switch`). Every
/// other `AudioSettings` field is Reload-class —
/// `player.reload_settings` above already covers it unconditionally.
pub(crate) fn audio_routing_changed(
    old: &qbz_audio::settings::AudioSettings,
    new: &qbz_audio::settings::AudioSettings,
) -> bool {
    old.backend_type != new.backend_type
        || old.output_device != new.output_device
        || old.alsa_plugin != new.alsa_plugin
        || old.alsa_hardware_volume != new.alsa_hardware_volume
        || old.exclusive_mode != new.exclusive_mode
        || old.dac_passthrough != new.dac_passthrough
        || old.skip_sink_switch != new.skip_sink_switch
}

/// Re-read `daemon_prefs.streaming_quality` into the live cell the driver's
/// background auto-advance reads (`daemon.rs::run`'s `quality_cell`). Manual
/// play/next/prev already re-read `daemon_prefs` fresh every call
/// (`api/playback.rs::resolve_quality`); this is what makes the passive
/// natural-end-of-track advance equally live.
pub(crate) fn reload_quality(state: &crate::api::ApiState) {
    let prefs = daemon_prefs::load_at(&state.roots.data);
    let fresh = playback_driver::quality_from_key(&prefs.streaming_quality);
    if let Ok(mut q) = state.quality.lock() {
        *q = fresh;
    }
}

/// Re-cache the QConnect device-name override from the data root's
/// settings.toml (so the NEXT connect uses whatever /// `settings set qconnect.device_name` most recently wrote — a rename applies
/// on the next connection, never forcing a reconnect on its own), then
/// reconcile the connect/disconnect state against the freshly-read
/// `startup_mode` (`settings set qconnect.startup_mode` — idempotent either way, see
/// `qconnect::QconnectControl`). A no-op before step 12 populates the cell.
pub(crate) async fn reload_qconnect(state: &crate::api::ApiState) {
    let Some(qc) = state.qconnect_control.get() else {
        return;
    };
    let root = state.roots.data.as_path();
    qc.refresh_device_name(root).await;
    let mode = crate::qconnect::transport::load_startup_mode_at(root);
    let should_connect = mode.auto_connects();
    if should_connect {
        if let Err(e) = qc.connect().await {
            log::info!("[reload] qconnect connect deferred: {e}");
        }
    } else if let Err(e) = qc.disconnect().await {
        log::warn!("[reload] qconnect disconnect failed: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Whether `notify` holds a permit, without waiting for one.
    async fn was_pulsed(notify: &tokio::sync::Notify) -> bool {
        tokio::time::timeout(std::time::Duration::from_millis(20), notify.notified())
            .await
            .is_ok()
    }

    fn deps_with_notifies() -> (
        DriverDeps,
        Arc<tokio::sync::Notify>,
        Arc<tokio::sync::Notify>,
    ) {
        let report = Arc::new(tokio::sync::Notify::new());
        let edge = Arc::new(tokio::sync::Notify::new());
        let (bus, _) = tokio::sync::broadcast::channel(8);
        let deps = build_driver_deps(
            Arc::new(std::sync::Mutex::new(qbz_models::Quality::Lossless)),
            new_shared(&PibuzConfig::default()),
            report.clone(),
            edge.clone(),
            bus,
        );
        (deps, report, edge)
    }

    /// Issue #2 on the resume path: a play that fails without changing
    /// `is_playing` makes no driver edge, so the stream-error latch itself must
    /// wake the report scheduler (and the events bridge), or the controller
    /// keeps showing "playing" over silence.
    #[tokio::test]
    async fn a_stream_failure_wakes_the_controller_report() {
        let (deps, report, edge) = deps_with_notifies();
        (deps.on_latch)("stream", "Device busy: output".to_string());
        assert!(
            was_pulsed(&report).await,
            "the report scheduler was not woken"
        );
        assert!(was_pulsed(&edge).await, "the events bridge was not woken");
    }

    #[tokio::test]
    async fn other_latches_leave_the_report_alone() {
        let (deps, report, _) = deps_with_notifies();
        (deps.on_latch)("transport", "offline".to_string());
        assert!(!was_pulsed(&report).await);
    }

    #[test]
    fn fresh_shared_state_has_no_latched_errors() {
        let shared = new_shared(&PibuzConfig::default());
        let s = shared.lock().unwrap();
        assert!(s.last_errors.auth.is_none());
        assert!(s.last_errors.stream.is_none());
        assert!(s.last_errors.transport.is_none());
    }

    // ========================== settings/reload ==========================

    fn base_audio_settings() -> qbz_audio::settings::AudioSettings {
        qbz_audio::settings::AudioSettings::default()
    }

    #[test]
    fn audio_routing_changed_false_when_nothing_moved() {
        let a = base_audio_settings();
        let b = base_audio_settings();
        assert!(!audio_routing_changed(&a, &b));
    }

    #[test]
    fn audio_routing_changed_true_for_each_reinit_class_field() {
        let base = base_audio_settings();

        let mut backend = base.clone();
        backend.backend_type = Some(qbz_audio::AudioBackendType::Alsa);
        assert!(audio_routing_changed(&base, &backend), "backend_type");

        let mut device = base.clone();
        device.output_device = Some("hw:CARD=D30,DEV=0".into());
        assert!(audio_routing_changed(&base, &device), "output_device");

        let mut plugin = base.clone();
        plugin.alsa_plugin = Some(qbz_audio::AlsaPlugin::PlugHw);
        assert!(audio_routing_changed(&base, &plugin), "alsa_plugin");

        let mut hw_vol = base.clone();
        hw_vol.alsa_hardware_volume = !base.alsa_hardware_volume;
        assert!(
            audio_routing_changed(&base, &hw_vol),
            "alsa_hardware_volume"
        );

        let mut excl = base.clone();
        excl.exclusive_mode = !base.exclusive_mode;
        assert!(audio_routing_changed(&base, &excl), "exclusive_mode");

        let mut pass = base.clone();
        pass.dac_passthrough = !base.dac_passthrough;
        assert!(audio_routing_changed(&base, &pass), "dac_passthrough");

        let mut lock_out = base.clone();
        lock_out.skip_sink_switch = !base.skip_sink_switch;
        assert!(audio_routing_changed(&base, &lock_out), "skip_sink_switch");
    }

    #[test]
    fn audio_routing_changed_false_for_reload_class_fields_only() {
        // Changing ONLY Reload-class fields must never trip a reinit.
        let base = base_audio_settings();
        let mut reload_only = base.clone();
        reload_only.gapless_enabled = !base.gapless_enabled;
        reload_only.stream_first_track = !base.stream_first_track;
        reload_only.stream_buffer_seconds = 7;
        reload_only.streaming_only = !base.streaming_only;
        reload_only.normalization_enabled = !base.normalization_enabled;
        reload_only.normalization_target_lufs = -18.0;
        reload_only.pw_force_bitperfect = !base.pw_force_bitperfect;
        assert!(!audio_routing_changed(&base, &reload_only));
    }
}
