//! Audio settings: the `[audio]` section of `settings.toml`, and the store
//! that reads and writes it.

use crate::{AlsaPlugin, AudioBackendType};
use qbz_models::settings_file::{self, Sections};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AudioSettings {
    pub output_device: Option<String>, // None = system default
    pub exclusive_mode: bool,
    pub dac_passthrough: bool,
    pub backend_type: Option<AudioBackendType>, // None = auto-detect
    pub alsa_plugin: Option<AlsaPlugin>,        // Only used when backend is ALSA
    pub alsa_hardware_volume: bool,             // Use ALSA mixer for volume (only with hw: devices)
    /// ALSA control device carrying the DAC's mixer, e.g. "hw:0" or
    /// "hw:CARD=Modius". Empty means derive it from `output_device`, which is
    /// right whenever that names a card.
    ///
    /// Set it when the output goes through a virtual PCM that has no mixer of
    /// its own -- moOde's `_audioout`, a dmix, a user's `.asoundrc` chain --
    /// and `alsa_hardware_volume` would otherwise have no mixer to open.
    #[serde(default)]
    pub alsa_mixer_device: String,
    /// When true, uncached tracks start playing via streaming instead of waiting for full download
    pub stream_first_track: bool,
    /// Initial buffer size in seconds before starting streaming playback (1-10, default 3)
    pub stream_buffer_seconds: u8,
    /// Seconds of COMPRESSED audio the downloader may run ahead of playback
    /// before it is parked until the decoder catches up.
    ///
    /// This is the memory bound for a playing track. Without it the feeder
    /// downloads at link speed — measured at 4.5 MB/s against ~0.26 MB/s of
    /// 24/96 playback — and the whole compressed track, 120-220 MB at Hi-Res,
    /// is resident within seconds.
    ///
    /// In seconds rather than bytes because a byte constant means a different
    /// amount of music at every quality: OwnTone's 384 KB is 2.18 s at CD and
    /// 0.33 s at 24/192. `0` takes the default.
    #[serde(default = "default_stream_window_seconds")]
    pub stream_window_seconds: u8,
    /// When true, skip L1+L2 cache writes (streaming-only mode). Offline cache still works.
    pub streaming_only: bool,
    /// Hard budget for the L1 (in-memory) audio cache, in megabytes.
    ///
    /// `0` means auto: derive it from the host's RAM via
    /// `qbz_models::system_capabilities` (17 %, capped at 400 MB), which is
    /// right for every box we know of. An explicit value overrides that — for
    /// a headless renderer sharing a Pi with MPD and a web stack, where the
    /// integrator knows the budget better than a fraction does.
    ///
    /// Read once, when the player builds its cache: changing it needs a
    /// daemon restart.
    ///
    /// Note that a value below one track's size stops that track being cached
    /// at all (`AudioCache::insert` refuses anything over the cap), and gapless
    /// needs the NEXT track cached — so setting this under ~120 MB disables
    /// Hi-Res gapless, and under ~35 MB disables gapless entirely.
    #[serde(default)]
    pub memory_cache_mb: u16,
    /// How a volume percentage becomes an amplitude multiplier: `perceptual`
    /// (MPD's exponential mapping, the default) or `linear` (the fraction
    /// scales amplitude directly). See [`crate::volume_curve`] for why linear
    /// makes a slider that is useful only in its bottom tenth. Software volume
    /// only — an ALSA hardware mixer owns its own, already dB-scaled, mapping.
    #[serde(default = "default_volume_curve")]
    pub volume_curve: String,
    /// ALSA buffer length in milliseconds for the direct (bit-perfect) path.
    /// `0` keeps the rate-derived default (500 ms at 192 kHz+, 250 ms from
    /// 96 kHz, 125 ms below); anything else is clamped to 50-4000 ms.
    ///
    /// Worth raising on a host where the writer thread competes with WiFi, an
    /// SD card and a shared USB bus: an underrun there is an audible click and
    /// a `Recovered from PCM error` line. Costs a few MB of DMA buffer and adds
    /// latency no renderer listener can perceive.
    #[serde(default)]
    pub alsa_buffer_ms: u16,
    /// Milliseconds of silence to keep queued while there is nothing to play;
    /// `0` (the default) turns the keep-alive off.
    ///
    /// Between two tracks that are not a gapless hand-off — an album ending, a
    /// prefetch that has not finished, a pause — the PCM is drained and left
    /// stopped, and a DAC that hears its clock stop often answers with a click
    /// and a drop into standby, then another click when the next track starts
    /// it again. A floor of silence keeps the clock running through the gap.
    ///
    /// Shairport Sync ships the same thing as `disable_standby_mode` (silence
    /// fed whenever the output buffer falls below a threshold) and MPD as
    /// `always_on`. Both default it off, and so does this: it holds the device
    /// open, which keeps other clients off a shared card and a DAC out of the
    /// standby some users want.
    ///
    /// Keep it SMALL — 50 ms is plenty. It is a floor, not a target, but
    /// whatever silence is queued is latency the next track waits behind.
    ///
    /// **Known broken as it stands; leave it off.** Measured on a Pi at 50 ms
    /// against a 24/96 stream: `resolve_keepalive_depth_ms` widened it to 62 ms,
    /// the ALSA ring was 250 ms, and `stop_threshold` is left at the ring
    /// length — so the device drains the silence it was given, finds the buffer
    /// empty, and the driver calls that an underrun. Top up, start, drain,
    /// XRUN, once every 76 ms: 32 `Recovered from PCM error (keep-alive)` lines
    /// in two seconds, against one real PCM error in the whole run.
    ///
    /// Two things follow. The feature does not do its job — the clock is
    /// stopped and restarted ~13 times a second rather than held running — and
    /// it is worst for its own audience, since a DAC that clicks when the clock
    /// stops would click at that rate instead of once per gap. It also buries
    /// the genuine underruns this log line exists to surface.
    ///
    /// Any depth below the ring underruns by construction while `stop_threshold`
    /// is the whole ring, so the fix is in that relationship or in the top-up
    /// cadence — not in choosing a different number here. moOde deliberately
    /// does not offer this control for that reason.
    #[serde(default)]
    pub dac_keepalive_ms: u16,
    /// Milliseconds of DECODED audio to keep buffered ahead of the DAC; `0`
    /// (the default) takes the host's memory profile figure.
    ///
    /// Distinct from [`Self::alsa_buffer_ms`], and the more important of the
    /// two. That one sizes the hardware ring the DAC drains; this one sizes the
    /// ring the DECODER fills, which is what stands between a network stall and
    /// a click. Before it existed the hardware ring was the only cushion, and a
    /// WiFi hiccup longer than 125 ms at CD rate was audible.
    ///
    /// Clamped to 250-30000 ms, and never allowed below three times the ALSA
    /// ring (the writer would deadlock against a hardware queue deeper than its
    /// own supply). Costs `rate * channels * 4` bytes per second: 353 KB/s at
    /// 44.1 kHz stereo, 1.5 MB/s at 192 kHz.
    #[serde(default)]
    pub pcm_ring_ms: u32,
    /// `SCHED_FIFO` priority for the ALSA writer thread; `0` disables the
    /// promotion and leaves it at ordinary priority.
    ///
    /// Needs `LimitRTPRIO=` in the service unit (both generated units set 20).
    /// Without it the request returns `EPERM`, which is logged once and
    /// otherwise harmless — playback is unaffected, just more exposed to a
    /// scheduling delay becoming a click on a busy Pi.
    ///
    /// Clamped to 0-20. See `qbz_audio::rt` for why the default is as low as 5.
    #[serde(default = "default_writer_rt_priority")]
    pub writer_rt_priority: u8,
    /// Write cached tracks to the L2 disk cache.
    ///
    /// False keeps caching in memory only: gapless still works (the next track
    /// is held in RAM), and the card is never written. Only sane on a host with
    /// room for the current AND next track — a Hi-Res pair is ~450 MB — which is
    /// why moOde offers it above 2 GB and not below. `streaming_only` remains the
    /// setting that disables caching altogether.
    #[serde(default = "default_cache_to_disk")]
    pub cache_to_disk: bool,
    /// Hard budget for the L2 (on-disk) audio cache, in megabytes. Ignored
    /// entirely when [`Self::cache_to_disk`] is false — there is no L2 then.
    ///
    /// `0` means take [`DEFAULT_DISK_CACHE_MB`], which is what this was before
    /// it was a setting: a constant compiled into the player, invisible and
    /// unchangeable. That is the wrong shape for the one number that decides how
    /// much of the card this daemon occupies, on exactly the small boards that
    /// route their cache to disk because they have no RAM for it.
    ///
    /// The cache enforces it by LRU, and sweeps down to it at startup when the
    /// budget has been LOWERED since the last run, so shrinking it takes effect
    /// on the next daemon start rather than waiting for the next eviction.
    ///
    /// Read once, when the player builds its cache: changing it needs a daemon
    /// restart. Same floor logic as the L1 budget — a cap below one track's size
    /// means nothing is ever cached, so gapless from disk stops working under
    /// ~120 MB at Hi-Res.
    #[serde(default)]
    pub disk_cache_mb: u16,
    /// When true, apply volume normalization using ReplayGain metadata.
    /// When false (default), the audio pipeline is 100% bit-perfect — no sample modification.
    pub normalization_enabled: bool,
    /// Target loudness in LUFS for normalization.
    /// Common values: -14.0 (Spotify/YouTube), -18.0 (audiophile), -23.0 (EBU broadcast)
    pub normalization_target_lufs: f32,
    /// When true, consecutive same-format tracks play without gap.
    /// Works on Rodio (PipeWire/Pulse) and ALSA Direct backends. Requires cached tracks.
    pub gapless_enabled: bool,
    /// When true, force PipeWire clock.force-quantum alongside clock.force-rate for bit-perfect.
    /// Reset both to 0 on stop. PipeWire-only, requires dac_passthrough.
    pub pw_force_bitperfect: bool,
    /// When true, skip `pactl set-default-sink` on stream creation.
    /// Preserves external routing (JACK, qjackctl, Reaper).
    /// Mutually exclusive with dac_passthrough.
    pub skip_sink_switch: bool,
}

impl AudioSettings {
    /// The backend that will actually open [`Self::output_device`].
    ///
    /// Read this, never `backend_type`, anywhere the answer decides how the
    /// device is opened. They differ in one case: an ALSA card id (`hw:`,
    /// `plughw:`, `front:CARD=`) under the "System" backend, or none, on
    /// Linux, which is ALSA. The System backend looks a device up by cpal's
    /// display label and cannot find a card by its PCM id, so that pair never
    /// opened through it: every track went to the legacy fallback, and
    /// playback cut out (issue #29). `audio.device` points users at
    /// `aplay -L`, whose names are exactly these, and a fresh install's
    /// backend is System, so it is the pair a user setting a device gets.
    ///
    /// A backend chosen on purpose is kept, and so is every other kind of
    /// device id: none is a card.
    pub fn effective_backend(&self) -> Option<AudioBackendType> {
        resolve_backend(
            self.backend_type,
            self.output_device.as_deref(),
            cfg!(target_os = "linux"),
        )
    }
}

/// [`AudioSettings::effective_backend`], with the host's having ALSA as an
/// argument so the rule is testable on every host.
fn resolve_backend(
    configured: Option<AudioBackendType>,
    device: Option<&str>,
    alsa_host: bool,
) -> Option<AudioBackendType> {
    let names_a_card = alsa_host && device.is_some_and(crate::device_filter::is_alsa_card_id);
    match configured {
        None | Some(AudioBackendType::SystemDefault) if names_a_card => {
            Some(AudioBackendType::Alsa)
        }
        other => other,
    }
}

/// Caching to disk is the default: it is what makes gapless work on the small
/// players that are most of the fleet.
fn default_cache_to_disk() -> bool {
    true
}

/// The L2 disk budget used when [`AudioSettings::disk_cache_mb`] is `0`.
///
/// 800 MB because that is the figure this shipped with as a hard-coded literal,
/// and it is a reasonable middle: ~4 Hi-Res albums, comfortably inside the free
/// space on the 8 GB card that is the smallest moOde supports, and large enough
/// that ordinary listening rarely evicts. Making it a named constant rather than
/// a magic number at the construction site is half the point of the setting.
pub const DEFAULT_DISK_CACHE_MB: u16 = 800;

/// See [`AudioSettings::stream_window_seconds`]. Eight seconds is ~4.8 MB at
/// 24/192 and ~2.1 MB at 24/96 — the same order as ohPipeline's 1.5 MB
/// reservoir, which is a shipping renderer against this same CDN.
fn default_stream_window_seconds() -> u8 {
    8
}

/// On by default. The promotion needs an rlimit the service unit grants, and
/// degrades to a single info line where it is absent, so defaulting it on costs
/// nothing on a host that cannot use it and is the right answer on every host
/// that can. See [`crate::rt`].
fn default_writer_rt_priority() -> u8 {
    crate::rt::DEFAULT_WRITER_RT_PRIORITY
}

/// Perceptual by default: it is what every other player on the host does, and a
/// linear amplitude fader is unusable above its bottom tenth
/// (see [`crate::volume_curve`]).
fn default_volume_curve() -> String {
    crate::volume_curve::VolumeCurve::Perceptual
        .as_key()
        .to_string()
}

impl Default for AudioSettings {
    fn default() -> Self {
        Self {
            output_device: None,
            exclusive_mode: false,
            dac_passthrough: false,
            // OOTB default is "System" (Some(SystemDefault)): play through the OS
            // default output, shared with other apps like any normal player — no
            // bit-perfect, no `pactl`. See AudioBackendType::default(). "Auto"
            // (None) and explicit backends (PipeWire / ALSA) are honored as-is;
            // this only sets what a fresh install lands on.
            //
            // History: this defaulted to Some(PipeWire) on Linux to dodge a rodio
            // DeviceSink-drop-on-resume race on the CPAL path (#375), but that
            // hard-required `pactl` and froze OOTB playback without it (#470). The
            // #375 race is covered by the cpal 0.17.3 / alsa 0.11 stream-drop
            // fixes, and "System" is the app-like default audiophiles override.
            backend_type: Some(AudioBackendType::default()),
            alsa_plugin: Some(AlsaPlugin::Hw), // Default to hw (bit-perfect)
            alsa_hardware_volume: false,       // Disabled by default (maximum compatibility)
            alsa_mixer_device: String::new(),  // Empty = derive from output_device
            stream_first_track: true,          // On by default (opt-out)
            stream_buffer_seconds: 2,          // 2 seconds initial buffer
            stream_window_seconds: default_stream_window_seconds(),
            streaming_only: false, // Disabled by default (cache tracks for instant replay)
            memory_cache_mb: 0,    // 0 = auto-size from host RAM
            volume_curve: default_volume_curve(),
            alsa_buffer_ms: 0,   // 0 = derive from the sample rate
            dac_keepalive_ms: 0, // 0 = off, like shairport-sync and MPD default it
            pcm_ring_ms: 0,      // 0 = take the host memory profile's figure
            writer_rt_priority: default_writer_rt_priority(),
            cache_to_disk: default_cache_to_disk(),
            disk_cache_mb: 0,                 // 0 = DEFAULT_DISK_CACHE_MB
            normalization_enabled: false,     // Off by default — preserves bit-perfect pipeline
            normalization_target_lufs: -14.0, // Spotify/YouTube standard
            gapless_enabled: true, // On by default — works for same-format tracks on all backends
            pw_force_bitperfect: false, // Off by default — experimental PipeWire feature
            skip_sink_switch: false, // Off by default — only for JACK/DAW routing setups
        }
    }
}

/// The `[audio]` section of `settings.toml` (see `qbz_models::settings_file`).
///
/// Holds a path, not a handle: every read goes to the file, so the next read
/// after a `pibuz settings set` from another process sees what it wrote.
pub struct AudioSettingsStore {
    root: PathBuf,
}

const SECTION: &str = "audio";

/// `backend_type` and `alsa_plugin` default to `Some`, and `None` means
/// "auto". TOML has no null and a key left out takes its default, so `None`
/// is written as this word instead of being left out.
const AUTO: &str = "auto";

impl AudioSettingsStore {
    /// The audio settings under `base_dir`. Creates nothing; the file appears
    /// on the first write.
    pub fn new_at(base_dir: &Path) -> Result<Self, String> {
        warn_about_sqlite_store(base_dir);
        Ok(Self {
            root: base_dir.to_path_buf(),
        })
    }

    /// Whether anything has ever written audio settings here.
    pub fn has_settings(&self) -> bool {
        settings_file::has_section(&self.root, SECTION)
    }

    /// The current settings, or the defaults when none were ever written. An
    /// error when `settings.toml` is there but does not parse.
    pub fn get_settings(&self) -> Result<AudioSettings, String> {
        from_section(&settings_file::load(&self.root)?)
    }

    fn update(&self, f: impl FnOnce(&mut AudioSettings)) -> Result<(), String> {
        settings_file::update(&self.root, |sections| {
            let mut settings = from_section(sections)?;
            f(&mut settings);
            to_section(sections, &settings)
        })
    }

    pub fn set_output_device(&self, device: Option<&str>) -> Result<(), String> {
        self.update(|s| s.output_device = device.map(str::to_string))
    }

    pub fn set_exclusive_mode(&self, enabled: bool) -> Result<(), String> {
        self.update(|s| s.exclusive_mode = enabled)
    }

    pub fn set_dac_passthrough(&self, enabled: bool) -> Result<(), String> {
        self.update(|s| s.dac_passthrough = enabled)
    }

    /// Switching to ALSA with no plugin chosen picks `Hw`.
    pub fn set_backend_type(&self, backend: Option<AudioBackendType>) -> Result<(), String> {
        self.update(|s| {
            s.backend_type = backend;
            if backend == Some(AudioBackendType::Alsa) && s.alsa_plugin.is_none() {
                log::info!(
                    "[AudioSettings] ALSA backend selected with no plugin set, defaulting to Hw"
                );
                s.alsa_plugin = Some(AlsaPlugin::Hw);
            }
        })
    }

    pub fn set_alsa_plugin(&self, plugin: Option<AlsaPlugin>) -> Result<(), String> {
        self.update(|s| s.alsa_plugin = plugin)
    }

    pub fn set_alsa_hardware_volume(&self, enabled: bool) -> Result<(), String> {
        self.update(|s| s.alsa_hardware_volume = enabled)
    }

    pub fn set_stream_first_track(&self, enabled: bool) -> Result<(), String> {
        self.update(|s| s.stream_first_track = enabled)
    }

    /// Clamped to 1-10.
    pub fn set_stream_buffer_seconds(&self, seconds: u8) -> Result<(), String> {
        self.update(|s| s.stream_buffer_seconds = seconds.clamp(1, 10))
    }

    /// Read when the player builds its cache, so it takes effect on the next
    /// daemon start.
    pub fn set_disk_cache_mb(&self, mb: u16) -> Result<(), String> {
        self.update(|s| s.disk_cache_mb = mb)
    }

    /// Read when the player builds its cache, so it takes effect on the next
    /// daemon start.
    pub fn set_cache_to_disk(&self, enabled: bool) -> Result<(), String> {
        self.update(|s| s.cache_to_disk = enabled)
    }

    /// The ALSA direct-path buffer length in ms; `0` restores the rate-derived
    /// default. Read when a stream opens, so it applies to the next track.
    pub fn set_alsa_buffer_ms(&self, ms: u16) -> Result<(), String> {
        self.update(|s| s.alsa_buffer_ms = ms)
    }

    /// Clamped 2..=60. Below two seconds a single WiFi hiccup empties the
    /// window; above a minute it stops being a window.
    pub fn set_stream_window_seconds(&self, seconds: u8) -> Result<(), String> {
        self.update(|s| s.stream_window_seconds = seconds.clamp(2, 60))
    }

    /// The decoded-audio ring depth in ms; `0` restores the host memory
    /// profile's figure. Read when a stream opens, so it applies to the next
    /// track.
    pub fn set_pcm_ring_ms(&self, ms: u32) -> Result<(), String> {
        self.update(|s| s.pcm_ring_ms = ms)
    }

    /// The ALSA writer thread's `SCHED_FIFO` priority; `0` turns the promotion
    /// off. Read once when the player starts, so it takes effect on the next
    /// daemon start.
    pub fn set_writer_rt_priority(&self, priority: u8) -> Result<(), String> {
        self.update(|s| s.writer_rt_priority = priority)
    }

    pub fn set_dac_keepalive_ms(&self, ms: u16) -> Result<(), String> {
        self.update(|s| s.dac_keepalive_ms = ms)
    }

    /// `perceptual` or `linear`. Read once when the player starts, so it
    /// takes effect on the next daemon start.
    pub fn set_volume_curve(&self, curve: &str) -> Result<(), String> {
        self.update(|s| s.volume_curve = curve.to_string())
    }

    /// The ALSA control device holding the DAC's mixer. Empty restores
    /// deriving it from the output device.
    pub fn set_alsa_mixer_device(&self, device: &str) -> Result<(), String> {
        self.update(|s| s.alsa_mixer_device = device.to_string())
    }

    /// The L1 audio-cache budget in MB. `0` restores auto-sizing.
    ///
    /// Clamped to 1024 MB: anything larger is a typo, and the L1 cache is not
    /// where a gigabyte of RAM belongs.
    pub fn set_memory_cache_mb(&self, megabytes: u16) -> Result<(), String> {
        self.update(|s| s.memory_cache_mb = megabytes.min(1024))
    }

    pub fn set_streaming_only(&self, enabled: bool) -> Result<(), String> {
        self.update(|s| s.streaming_only = enabled)
    }

    pub fn set_normalization_enabled(&self, enabled: bool) -> Result<(), String> {
        self.update(|s| s.normalization_enabled = enabled)
    }

    pub fn set_gapless_enabled(&self, enabled: bool) -> Result<(), String> {
        self.update(|s| s.gapless_enabled = enabled)
    }

    pub fn set_skip_sink_switch(&self, enabled: bool) -> Result<(), String> {
        self.update(|s| s.skip_sink_switch = enabled)
    }

    pub fn set_pw_force_bitperfect(&self, enabled: bool) -> Result<(), String> {
        self.update(|s| s.pw_force_bitperfect = enabled)
    }

    pub fn set_normalization_target_lufs(&self, target: f32) -> Result<(), String> {
        self.update(|s| s.normalization_target_lufs = target)
    }
}

/// `[audio]` as an [`AudioSettings`], with `auto` read back as `None`.
fn from_section(sections: &Sections) -> Result<AudioSettings, String> {
    let mut table: toml::Table = sections.get(SECTION)?;
    let backend_auto = take_auto(&mut table, "backend_type");
    let plugin_auto = take_auto(&mut table, "alsa_plugin");
    let mut settings: AudioSettings = toml::Value::Table(table)
        .try_into()
        .map_err(|e| format!("{} [{SECTION}]: {e}", sections.file().display()))?;
    if backend_auto {
        settings.backend_type = None;
    }
    if plugin_auto {
        settings.alsa_plugin = None;
    }
    Ok(settings)
}

fn take_auto(table: &mut toml::Table, key: &str) -> bool {
    let auto = table.get(key).and_then(toml::Value::as_str) == Some(AUTO);
    if auto {
        table.remove(key);
    }
    auto
}

/// Write `settings` as `[audio]`, with `None` spelled `auto`.
fn to_section(sections: &mut Sections, settings: &AudioSettings) -> Result<(), String> {
    let mut table = match toml::Value::try_from(settings) {
        Ok(toml::Value::Table(t)) => t,
        Ok(_) => unreachable!("a struct serializes to a table"),
        Err(e) => return Err(format!("[{SECTION}]: {e}")),
    };
    for (key, is_auto) in [
        ("backend_type", settings.backend_type.is_none()),
        ("alsa_plugin", settings.alsa_plugin.is_none()),
    ] {
        if is_auto {
            table.insert(key.to_string(), toml::Value::String(AUTO.to_string()));
        }
    }
    sections.set(SECTION, &table)
}

/// `audio_settings.db`, the SQLite store before `settings.toml`. 2.7.0 to 2.9.x
/// folded it in and deleted it; this version cannot read it. Say so rather
/// than silently starting from defaults, and leave the file alone.
fn warn_about_sqlite_store(root: &Path) {
    let db = root.join("audio_settings.db");
    if db.exists() && !settings_file::has_section(root, SECTION) {
        log::warn!(
            "[settings] {} is from a pibuz older than 2.7.0, which this version \
             cannot read; audio settings are at their defaults",
            db.display()
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unique_test_dir(name: &str) -> std::path::PathBuf {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!("qbz-audio-{name}-{}-{nonce}", std::process::id()))
    }

    fn fresh_store(name: &str) -> (std::path::PathBuf, AudioSettingsStore) {
        let dir = unique_test_dir(name);
        let store = AudioSettingsStore::new_at(&dir).expect("open store in temp dir");
        (dir, store)
    }

    #[test]
    fn audio_settings_default_values_are_stable() {
        let settings = AudioSettings::default();

        // OOTB default is "System" — the OS default output (#470).
        assert_eq!(settings.backend_type, Some(AudioBackendType::SystemDefault));
        assert_eq!(settings.alsa_plugin, Some(AlsaPlugin::Hw));
        assert!(settings.gapless_enabled);
        assert!(!settings.skip_sink_switch);
    }

    /// Issue #29: `audio.device hw:Headphones` on an install whose backend is
    /// the default "System". That backend finds a device by cpal's display
    /// label ("bcm2835 Headphones, ...") and can never match a PCM id, so
    /// every open failed over to the legacy path and playback cut out on a
    /// Pi 3B+. A card id is something only the ALSA backend opens.
    #[test]
    fn a_card_id_under_the_system_backend_is_opened_by_alsa() {
        for device in [
            "hw:Headphones",
            "hw:CARD=Headphones,DEV=0",
            "hw:1,0",
            "plughw:1,0",
            "front:CARD=Headphones,DEV=0",
        ] {
            for configured in [None, Some(AudioBackendType::SystemDefault)] {
                assert_eq!(
                    resolve_backend(configured, Some(device), true),
                    Some(AudioBackendType::Alsa),
                    "{configured:?} + {device}"
                );
            }
        }
    }

    #[test]
    fn a_backend_chosen_on_purpose_is_kept() {
        for backend in [
            AudioBackendType::Alsa,
            AudioBackendType::PipeWire,
            AudioBackendType::Pulse,
            AudioBackendType::Jack,
        ] {
            assert_eq!(
                resolve_backend(Some(backend), Some("hw:Headphones"), true),
                Some(backend)
            );
        }
    }

    /// Only card ids move. A display label, a sound-server alias and a named
    /// config PCM stay where they are: the System backend and the legacy path
    /// already have an answer for each, and none is a card.
    #[test]
    fn devices_that_are_not_card_ids_keep_the_system_backend() {
        let system = Some(AudioBackendType::SystemDefault);
        for device in [
            None,
            Some("default"),
            Some("pipewire"),
            Some("bcm2835 Headphones, bcm2835 Headphones"),
            Some("_audioout"),
            Some("sysdefault:CARD=Headphones"),
        ] {
            assert_eq!(resolve_backend(system, device, true), system, "{device:?}");
        }
        assert_eq!(resolve_backend(None, None, true), None);
    }

    /// There is no ALSA off Linux: a CoreAudio name is never promoted.
    #[test]
    fn nothing_is_promoted_off_linux() {
        let system = Some(AudioBackendType::SystemDefault);
        assert_eq!(
            resolve_backend(system, Some("hw:Headphones"), false),
            system
        );
    }

    #[test]
    fn audio_settings_store_returns_current_defaults() {
        let (dir, store) = fresh_store("defaults");

        let settings = store.get_settings().expect("get settings");

        // A store nothing has written to IS the defaults: the OOTB backend
        // "System" (#470), and the struct's own answer for every field. The
        // SQLite store used to disagree with the struct on two of them.
        assert_eq!(settings.backend_type, Some(AudioBackendType::SystemDefault));
        assert_eq!(settings.alsa_plugin, Some(AlsaPlugin::Hw));
        assert!(settings.gapless_enabled);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn backend_null_stays_auto_on_reopen() {
        // A NULL backend_type means "Auto" (system default output). It must be
        // preserved across restarts — never backfilled to a concrete backend on
        // store open (the old #375 backfill hard-coded PipeWire and froze OOTB
        // playback on hosts without `pactl`, #470). Only an explicit write
        // changes it.
        let dir = unique_test_dir("backend-null-auto");
        {
            let store = AudioSettingsStore::new_at(&dir).expect("open store");
            store.set_backend_type(None).expect("Auto backend");
            store.set_alsa_plugin(None).expect("Auto plugin");
        }
        // Spelled out, because a key left out of the file takes its default,
        // and the default is not None.
        let text = std::fs::read_to_string(settings_file::path(&dir)).unwrap();
        assert!(text.contains("backend_type = \"auto\""), "{text}");
        assert!(text.contains("alsa_plugin = \"auto\""), "{text}");

        let reopened = AudioSettingsStore::new_at(&dir).expect("reopen store");
        let settings = reopened.get_settings().expect("get settings");

        assert_eq!(settings.backend_type, None);
        assert_eq!(settings.alsa_plugin, None);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn switching_to_alsa_sets_default_plugin_when_missing() {
        let (dir, store) = fresh_store("alsa-plugin-default");
        store.set_alsa_plugin(None).expect("clear alsa plugin");

        store
            .set_backend_type(Some(AudioBackendType::Alsa))
            .expect("set backend");
        let settings = store.get_settings().expect("get settings");

        assert_eq!(settings.backend_type, Some(AudioBackendType::Alsa));
        assert_eq!(settings.alsa_plugin, Some(AlsaPlugin::Hw));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn stream_buffer_seconds_clamps_to_valid_range() {
        let (dir, store) = fresh_store("stream-buffer-clamp");

        store.set_stream_buffer_seconds(0).expect("set low buffer");
        assert_eq!(
            store
                .get_settings()
                .expect("get settings")
                .stream_buffer_seconds,
            1
        );

        store
            .set_stream_buffer_seconds(99)
            .expect("set high buffer");
        assert_eq!(
            store
                .get_settings()
                .expect("get settings")
                .stream_buffer_seconds,
            10
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn settings_persist_and_reopen_all_new_fields() {
        let dir = unique_test_dir("persist-new-fields");
        {
            let store = AudioSettingsStore::new_at(&dir).expect("open store");
            store
                .set_skip_sink_switch(true)
                .expect("set skip sink switch");
        }

        let reopened = AudioSettingsStore::new_at(&dir).expect("reopen store");
        let settings = reopened.get_settings().expect("get settings");

        assert!(settings.skip_sink_switch);
        let _ = std::fs::remove_dir_all(dir);
    }
}
