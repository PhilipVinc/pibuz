# Changelog

Notable changes per release. Versions are plain semver; releases are `vX.Y.Z`
tags on `main`.

## 2.10.0 — 2026-12-13

### Fixed

- **The first "next" after the Qobuz app joins a playing session plays the
  track it names** (issue #27). The app opens with a "state unknown" that
  pibuz kept as the session's state, so a skip that stated no state of its
  own only moved the queue cursor, and the old track played on. The answer to
  the join no longer tells the app "unknown" while pibuz plays, either. A
  skip that names no position also no longer leaves the previous track's
  time behind, which the play the app sends after it could seek the new
  track to.
- **An `aplay -l`/`aplay -L` card such as `hw:Headphones` plays through ALSA
  even when the backend is left at "System"** (issue #29). The System backend
  looks a device up by its display name, so it could never find one named by
  its ALSA id: every track fell back to an older output path, and playback
  cut out while the app showed it playing. A `hw:`, `plughw:` or
  `front:CARD=` device under "System" is now opened by the ALSA backend, as
  if `audio.backend alsa` were set, and `/api/status` reports `alsa` for it.
  A backend you chose yourself is left alone.
- **Hi-Res tracks on a card without their rate play, resampled by ALSA.** A
  raw card asked for a rate it does not have (the Raspberry Pi's headphone
  jack stops at 48 kHz) used to be handed to an older output path "to
  resample", which could not find the card and played on the default device
  instead. It now goes to `plughw:`, ALSA's own converter in front of the
  same card, as a format the card lacks already did.
- **A device named by its ALSA id is found wherever pibuz looks for it.**
  Every lookup outside the ALSA backend's direct path compared the setting
  with the device's display name, which is never an ALSA id. The ALSA
  backend's own fallbacks now find `hw:CARD=X,DEV=0` and the like, `hw:X` and
  `hw:N,M` find the same card as its `CARD=`/`DEV=` spelling, and a device
  picked from the System backend's list is no longer refused as an "ALSA
  plugin PCM" on Linux.
- **`/api/status` no longer reports `device_present: false` for a card named
  `hw:CARD=X,DEV=0`, `plughw:CARD=X` or `hw:X`** while it is not open. Only
  `hw:N,M` with a card number was understood.
- **pibuz no longer plays on another output when it cannot open the one you
  named.** When the configured device could not be found, or would not open,
  the fallback path played the track on the system default — HDMI on a Pi —
  while the app showed it playing. It now fails the play and says why, as it
  already did for a busy device. With no device configured, the default is
  still what plays.

### Changed

- **The audio device is released at once when the Qobuz app moves playback
  to another device** (issue #28). pibuz used to stop at once but keep the
  device open for two more seconds, and on moOde a source started on the
  same DAC in that window (MPD, which does not retry) failed with "Device or
  resource busy". A pause, and the stop inside a track change, still keep
  the device for a moment, so the next Play reuses it without a click.

### Removed

- **SQLite is gone from the build, with the `sqlite-migrate` feature.** It
  only read the `audio_settings.db` and `qconnect_settings.db` that pibuz
  before 2.7.0 kept its settings in, once, into `settings.toml`. Any install
  that has started 2.7.0 or later has already been migrated and is
  unaffected. One upgrading straight from an older version starts from
  default settings, as a new Connect device, and logs a warning naming the
  old file, which it leaves where it is; to keep those settings, run any
  2.7.0 to 2.9.x release once first.

## 2.9.0 — 2026-12-02

### Added

- **Plays are reported to Qobuz**, as the official players report them:
  `reportStreamingStart` when a track starts and `reportStreamingEndJson`
  with how long it was listened to when it stops (issue #21). The start
  report is what Qobuz's own Last.fm scrobbling follows. Only tracks this
  process streamed from Qobuz are reported, previews never; a report that
  fails on the network is retried for a while, in memory only, and the play
  in progress when the daemon stops gets one last try. The log says what was
  reported, or why not, under `[PlayReport]`.

### Changed

- **The log is in the XDG state folder.** It moves from `<data>/logs/pibuz.log`
  (`~/.local/share/pibuz/logs/`) to `$XDG_STATE_HOME/pibuz/logs/pibuz.log`
  (`~/.local/state/pibuz/logs/`), which is where the XDG spec puts logs.
  Where there is no state folder (macOS), and under a `data_root` override,
  it stays in the data folder, so a container keeps everything in one place.
  `pibuz config path` shows where it is. The first start removes the old
  `<data>/logs` folder, with the log of the last run before the upgrade.
- **The first start removes everything pibuz left in its old places**, not
  only the old disk cache files: the Qobuz token cache
  (`~/.cache/qbz/bundle_tokens.json`), the old log
  (`~/.local/share/qbz/logs/qbz.log` and `.prev`), and the empty
  `~/.config/pibuz` that every version up to 2.7.2 created. Each old folder
  goes once it is empty. Only those named files are removed, so anything else
  in a `qbz` folder stays, and a `~/.config/pibuz` holding a `pibuz.toml` is
  kept.

### Fixed

- **Playback through CamillaDSP no longer stops after two seconds** (issue
  #22). With CamillaDSP on, moOde sends `_audioout` through the `cdsp` ALSA
  plugin, whose delay does not count the audio CamillaDSP holds behind it. A
  stream that has just started fills that buffer faster than real time, and
  the check for a DAC that stopped converting took it for a dead device:
  "the output device stopped converting audio: it took 1.4 s in 705 ms",
  then the same after the reopen, then a stop. A start, and a resume after a
  pause, may now take up to 1.5 s of audio beyond the clock once, within their
  first two seconds. A device that is really dead from the start is caught up
  to that much later; one that dies mid-track is caught exactly as before.
  `audio.alsa_buffer_ms = 500`, the workaround, is no longer needed.
- **Clearing the queue in the Qobuz app no longer restarts the last track.**
  The player kept the paused track as a one-track queue the cloud did not
  hold, pushed it back two seconds later, and the cloud started it again
  from 0:00 (issue #20). The player now follows the clear all the way; the
  stop that comes with it no longer tries to seek, and its answer no longer
  names tracks the cleared queue does not hold. While the queue is empty,
  every state report says it is on no item with the cloud's own `-1`: left
  out, the item read as item 0, the cloud refused each report as "Current
  track not found in queue nor autoplay", dropped the renderer, and never
  played the next album the phone picked.
- **A pause of more than two seconds no longer skips the next track.** Such a
  pause releases the audio device, and the next track, already fetched and
  queued for a gapless hand-off, went with it while the player still counted
  it as queued. Resuming played the current track alone; at its end the player
  moved on to a next track there was no audio for, read the silence as that
  track having finished, and went on to the one after. Resuming now queues the
  next track again, as a seek already did, so it plays, gaplessly.
- **The log file has each line as soon as it is logged.** It went through an
  8 KB buffer that nothing flushed, so it read 0 bytes for the first minutes
  of every run, and a crash lost the lines that explained it.
- **Muting at volume 0 and unmuting goes back to the level you had.** It went
  to a fixed 70%: at 36%, `pibuz volume 0`, `pibuz mute`, `pibuz mute` came
  back almost twice as loud. It now restores the last level above 0, which is
  at worst the startup level (`qconnect.initial_volume`, the "initial volume"
  on moOde's renderer page) a session set when it joined.
- **`pibuz unmute`** is the same as `pibuz mute off`.

## 2.8.1 — 2026-11-14

### Fixed

- **A volume change from the app while muted no longer leaves the app
  showing the mute.** The level ended the mute and the box played, but only
  the level was reported, so the app kept its mute icon on until the next
  mute toggle. The unmute is now reported too.
- **A volume change from the app reaches `/api/events` and the event hook at
  once.** It waited for the next wake of the events bridge, up to two seconds,
  while a change made through the control API went out at once.
- **A short Qobuz outage no longer leaves the renderer silently broken.** The
  credential the Qobuz app hands over lasts an hour, and pibuz renewed it only
  in the last five minutes. When Qobuz's renewal endpoint failed for those five
  minutes, the credential expired and could not be renewed any more, but the
  device still showed as connected in the app. Every play then failed with a
  401 until pibuz was restarted. Renewal now starts halfway through the
  token's life, so an outage of up to 30 minutes is ridden out. If the
  credential is lost anyway (expired, or refused by Qobuz), pibuz drops the
  session so the device stops showing as connected. `pibuz status` reports
  the reason under `last_errors.auth`, and picking the device in the app again
  reconnects it.
- **A play refused with a 401 is checked at once.** Pibuz renews the
  credential once; if Qobuz refuses that renewal, or refuses a play again
  within ten minutes of it, pibuz drops the session as above instead of
  waiting for the next scheduled renewal. A 403 from the renewal no longer
  counts as a refused credential, and a renewal that hangs gives up after
  20 s instead of stalling renewals for good.
- **Stopping pibuz no longer leaves a Qobuz Connect session running behind
  it.** A session being torn down when the daemon stopped, or when a second
  handoff replaced the first, could keep running and hold the audio device;
  a settings reload during shutdown could also start a new one.

## 2.8.0 — 2026-11-06

### Changed

- **Everything the daemon writes is in its own folders**, which `pibuz config
  path` now lists in full and `data_root` now moves. The log is
  `<data>/logs/pibuz.log` (it was `~/.local/share/qbz/logs/qbz.log`), and the
  disk cache and the Qobuz token cache are in the cache folder (they were in
  `~/.cache/qbz`). The old cache files are deleted at the first start, and the
  folder with them once it is empty; the old log and token files are left
  alone, since other software also uses `qbz` folders. On a box where only
  pibuz did, `rm -r ~/.local/share/qbz ~/.cache/qbz` clears them.
- **`pibuz config path` shows only what is there.** It used to name a cache
  folder nothing used and a systemd unit that was not installed, and to leave
  out the log and the real cache. `pibuz.toml` is marked as optional, and the
  empty `~/.config/pibuz` is no longer created. `pibuz config show` points to
  `pibuz settings show` for everything it does not cover.
- **Qobuz Connect is on by default.** pibuz does nothing else, yet a fresh
  install stayed invisible to the Qobuz apps until something ran
  `pibuz qconnect enable`. A box with `startup_mode = "off"` already in its
  `settings.toml` keeps it; `pibuz settings set qconnect.startup_mode on`
  turns it on.
- **Every command says what it does in `--help`**, and
  `pibuz settings set --help` lists every key with the values it accepts.
  `--quiet`, which never did anything, is no longer listed.

### Deprecated

- **`pibuz qconnect enable|disable|name`.** Each one is a setting:
  `pibuz settings set qconnect.startup_mode on|off` and
  `pibuz settings set qconnect.device_name "<name>"`. The commands still
  work, print a note on stderr, and are gone from `--help`; they will be
  removed once moOde no longer runs `pibuz qconnect enable` on every start.

### Fixed

- **`/api/events` delivers each event as it happens.** The stream went out
  through tiny_http's chunked writer, which holds 8 KB before sending, so
  clients — `pibuz watch`, `curl -N`, a script — got it in bursts tens of
  seconds apart and saw nothing at all for the first stretch, not even the
  headers (reported on #6). Every frame is now its own chunk, flushed at
  once; HTTP/1.0 clients get bare frames and a closing connection.
- **A skip no longer waits about 5 s for the new track's first byte** while a
  gapless prefetch is downloading. The time went on looking up the CDN's
  name, not on the CDN: on a saturated Wi-Fi downlink, roughly one lookup in
  four lost a packet and waited out the system resolver's 5 s retry. The
  daemon now remembers each host's last answer, uses it at once and refreshes
  it in the background, so a connection waits on a lookup only for a host's
  first one, or after half an hour unused. A lookup slower than a second is
  logged as `[dns]`.
- **A 16-bit track plays from the cache with a hi-res tier selected** (#9,
  thanks to Gjuju). A tier is a ceiling, so Hi-Res on a track mastered at 16
  bits gets the 16-bit file — but the cache demanded 24 bits for either
  hi-res tier, refused that copy on every play and fetched the same file
  again, so a skip to a prefetched track took seconds instead of a fraction
  of one. The player now remembers the depth Qobuz served each track at, and
  accepts a copy that is already the best there is. The record is in memory,
  so after a restart a disk-cached 16-bit track is fetched again once.
- **A DAC that stops answering no longer plays the queue through in
  silence.** When a USB DAC stopped responding mid-track (seen after a moOde
  restart), ALSA kept accepting audio and throwing it away, so a six-minute
  track went by in about 25 seconds, reported as playing, and the queue moved
  on to the next track the same way. The daemon now notices when audio goes
  out faster than the DAC's clock can play it — at once for a mid-track death,
  within a few seconds even when the audio is only arriving at one and a half
  times real time. A DAC whose clock stops instead, which used to leave
  playback "playing" in silence for ever, is noticed after two seconds without
  progress, and so is an output write that fails outright. In each case the
  daemon closes the device, reopens it, and carries on from where the sound
  stopped, with the next gapless track still queued; reopening is what brought
  the DAC back on the Pi. If it fails again within 30 seconds, playback stops
  there with an error. A failure in the last seconds of a track no longer
  moves the queue on.

## 2.7.2 — 2026-10-27

### Fixed

- **A queue that has played out no longer tells the event hook `stopped`**
  (#6). At rest on its first track nothing is loaded, so the hook heard
  `paused` and then, seven seconds later, `stopped` — the same event a
  controller disconnect produces. moOde reads that as the client leaving and
  restarts the daemon, so the box dropped out of the app after every album
  and came back at `qconnect.initial_volume`. The at-rest queue is now
  `paused`, as the app and `/api/status` already showed it, for as long as
  this box holds the render; a disconnect while at rest is still `stopped`.
- **A skip or a pause no longer puts the first track picked back on the
  phone** (#5). The answer to every play, pause and skip left out the queue
  item, which the wire reads as item 0, the head of the queue: each skip
  slid to the new song, flashed back to the first one and slid on again, and
  a pause left the phone on the first one, so play then started it. The
  answer now names the item, and states that track's own length.
- **A skip shows the arriving track while its stream URL resolves** (#5),
  instead of the one being left for up to a second.
- **One writer stages a track to the disk cache at a time** (#5). A gapless
  prefetch and the live stream of the same track could write one `.part`
  together, losing the track or caching one that decodes as noise.
- **A skip near the end of a track loads the new one once.** When the
  stream's first range was slow (about 5 s from the CDN) and the outgoing
  track ran out meanwhile, the new track was streamed a second time and the
  skip took twice as long.
- **A gapless prefetch is called off when the listener skips past it.** It
  used to run to the end, up to 220 MB of Hi-Res through the network and
  onto the card for a track nobody would hear, and to hold the playback
  driver for as long. A skip to the track being prefetched plays it from
  that fetch if it lands before the stream opens.

### Added

- **`QconnectSessionChanged` fires when the render moves**, not only when the
  cloud connection does, and carries `is_active` (`QBZ_IS_ACTIVE` in the
  hook): true while this box is the session's active renderer. A controller
  that disconnects or switches to other speakers turns it false while
  `session_active` stays true.

## 2.7.1 — 2026-10-18

### Fixed

- **A mute on the box now shows in the Qobuz app as a mute, and so does its
  unmute** (#4). `POST /api/playback/volume {"mute": ...}` used to reach the
  app as a volume of 0, dragging its slider to the bottom, and the unmute
  was never reported, so the app stayed at 0 while the box played. It is now
  sent as the app's own mute message, the slider keeps the level, and the
  cloud's echoes of a 0 level or an unmute — which arrive with the field left
  out — are read as such instead of being dropped.
- **The box and the app share one mute.** A mute from the app is the daemon's
  mute too: `/api/status` reports it, and the box can unmute it. A level set
  from the app ends a box-side mute, as one set on the box already did, and a
  cast no longer unmutes a muted box by applying `qconnect.initial_volume` —
  that becomes the level the unmute restores.
- **A queue that has played out comes to rest on its first track, paused**,
  as it does in the Qobuz apps, so play starts the queue again. The box used
  to stop on the last track and tell the app "paused at the end" of it, and
  play then did nothing — the player ignored a resume of a track that had
  already ended. Nothing is loaded at rest, so the audio device stays free.
- **Dragging the volume slider no longer floods the cloud.** Every step of a
  drag was answered with its own volume report — 45 in three seconds — and
  once the cloud dropped the connection mid-drag (`Message gap too large`,
  back about 8 s later). A drag is now acknowledged at most every 250 ms, ending
  on the level it stopped at, and the box no longer re-reports the app's own
  steps as changes of its own: only a volume or mute set on the box itself
  goes out as one.
- **Seeks, and casts that start mid-track, wait for the CDN once instead of
  twice.** The first fetch of a seek opened exactly at its estimated byte,
  and the decoder's search for a frame boundary then stepped back 179-428 KB
  into a gap that needed a second fetch: two ~5 s waits for a cold offset,
  10.5 s for one seek on a Pi. Every fetch a seek opens now starts 1.5 MB
  early (the largest step measured was 1.04 MB, on a 24/96 track), and the
  buffer keeps 2 MB behind playback so that head start is still there when
  the decoder looks back for it. About 0.4 s of extra download per seek.
- **Seeking backwards shows the spinner while it loads.** The phone was told
  the track was playing at the OLD position, its clock still running, until
  the audio arrived and it jumped to where you seeked. A seek is now only
  "arrived" once the clock has come back down; and the "clock is BELOW the
  offset" error no longer fires on every slow forward seek.

## 2.7.0 — 2026-10-15

### Changed

- **The Qobuz apps show this box as a streamer, not a laptop.** The device
  type announced to Connect is now `STREAMER` (2); it was `COMPUTER` (5), a
  leftover of the desktop app this daemon forked from. It only picks the icon
  next to the name, and `settings set qconnect.device_type <type>` picks
  another: any of the protocol's names (`speaker`, `streamer`, `tv`,
  `soundbar`, `computer`, `mobile`, `cast`, `headphones`, `tablet`). Like the
  name, it applies on the next connect. The LAN pairing surface (mDNS TXT and
  `get-display-info`), which said `SPEAKER` regardless, now names the same
  type; the mDNS record follows a change on the next daemon start.
  **The `QBZ_QCONNECT_DEVICE_TYPE` environment variable is gone**, replaced by
  the setting; a value left in a service file is now ignored.
- **`qconnect.volume_mode locked` tells the controller its volume is fixed.**
  The device now advertises remote volume control as NOT_ALLOWED in that mode,
  so the Qobuz controller disables its volume slider instead of offering one
  that snaps back. `software` and `external` still advertise ALLOWED. Like the
  mode itself, a change applies on the next connect.
- **Starting the daemon no longer makes it the session's output.** On a
  fresh connect to a session with nothing playing anywhere, the daemon used to
  claim the active-renderer slot on its own — an auto-claim inherited from the
  desktop app, where opening the app is a choice to play there. On a headless
  box it meant every start, and so every moOde renderer toggle, quietly took
  over an idle session. Now a phone decides, by casting to it or handing it
  the session over the LAN. A connection that drops and comes back still
  reclaims the slot it held, as the official client does.

- **Settings live in one file: `settings.toml` in the data root.** It has a
  section per CLI domain (`[audio]`, `[playback]`, `[qconnect]`, `[hooks]`) and
  replaces `audio_settings.db`, `qconnect_settings.db` and `daemon_prefs.json`.
  Each old file is folded in the first time its settings are read, then
  deleted. The Connect device id comes across, so phones still know the box.
  Writes are locked and atomic, so `settings set` and the daemon can write at
  once, and a file that does not parse is never overwritten. If `[audio]` does
  not parse the daemon refuses to start, naming the file and line, rather than
  playing with default output settings. **Downgrading after this release loses
  settings**: an older pibuz finds no `.db` files and starts as a new Connect
  device. Reading the old SQLite files is the `sqlite-migrate` feature, on by
  default, and the only reason a default build still contains SQLite.
- **The loudness cache is a text file, `loudness_cache.tsv`.** It replaces
  `loudness_cache.db`, which is deleted rather than migrated, so tracks are
  measured again on their next play. It only matters with normalization on.
- **Faster to build from source.** A cold `cargo build --release` does
  roughly a third less work: the TUI, D-Bus, `regex`, unused codecs and the
  desktop settings code are gone (see Removed), and seldom-run dependencies
  build at a lower optimization level.

### Fixed

- **A busy output device is recognized as busy by what ALSA said, not by the
  words in the message.** Failures to open the DAC were sorted into busy,
  unsupported format, permission and not-found by searching the error text,
  which also names the device and the step that failed, and "format" was
  looked for before "busy". A busy device could therefore be taken for one
  that did not support the format and sent to `plughw:` instead of waiting for
  whoever held it. The error code ALSA returned now decides wherever it names
  the cause.
- **A track that fails to load is reported to the session as a playback
  error**, the way the official renderer does, instead of the controller only
  seeing it stop. The type follows the web player's mapping: no rights or no
  subscription is "not streamable", a track gone from the catalogue is "not
  found", an API or auth failure is a "service error", and anything local (a
  busy device, a decode failure) is "other". A network failure is not reported,
  as the official renderer does not report one either.
- **Next in repeat-one now skips.** A skip from the box itself — moOde,
  `pibuz next`/`prev`, MPRIS — in repeat-one restarted the current song
  instead of moving on. A manual skip now turns repeat-one off and then moves,
  as the official player does; a track that simply ends still repeats.
- **A repeat mode changed on the box reaches the controller.** Repeat changes
  made locally (the skip above, `pibuz repeat …`) were never sent to the
  session, so the phones kept showing the old mode. They are now sent as soon
  as they happen, only while the box is the active renderer, and never before
  the session has said what its own mode is.
- **The controller's position is accurate to the millisecond.** Positions were
  reported in whole seconds, so the controller's scrubber, which counts on
  from the last report, could sit up to a second behind the music.
- **176.4 kHz tracks are reported at the top Hi-Res tier.**
  The file quality reported to the controller now uses the web player's tiers:
  anything above 96 kHz is the top Hi-Res tier (176.4 kHz was reported one
  tier down), and the fifth tier, which the apps never offer, is no longer
  reported for 352.8/384 kHz.
- **Session-level errors from the Qobuz cloud are logged.** The Connect
  envelope's own `error` field was never decoded, so any error the server
  sent there vanished without a trace. It is now logged as
  `[QConnect] Server error <code>: <message>`.
- **A track Qobuz only offers as a 30 s preview plays as one.** For a track
  the account cannot stream (a purchase-only album, say), Qobuz hands out a
  30 s sample instead of the file. The daemon played it against the
  catalogue's full length, so the controller's progress bar ran on past the
  end, the track never advanced, and a resume from the phone afterwards
  wedged the player in "playing" with nothing coming out. The preview is now
  reported at its real length, a start offset past it starts from the top,
  it ends like any other track, and it is never written to the cache as if
  it were the track. The log says so:
  `[QConnect] Track N: playing Qobuz's 30s preview from 0s`. A resume after a
  track has ended is now ignored instead of restarting a spent stream.

### Removed

- **`pibuz setup`, the terminal UI.** Every setting it offered is a `pibuz
  settings set` key.
- **MPRIS and the PipeWire DAC reservation, and with them D-Bus.** Both were
  desktop integrations: a media widget and media keys, and a handshake asking a
  desktop sound server to release the DAC. `audio.reserve_dac_while_running`,
  pibuz.toml's `[mpris]` table and the `QBZD_MPRIS` variable are gone too.
- **`pibuz settings export --from desktop`.** It read the desktop app's own
  stores. Bundles exported by the desktop app still import.
- **Settings that changed nothing.** `playback.autoplay`,
  `playback.persist_session`, `playback.resume_playback_position` and
  `playback.mpris` were never read. `settings set` still accepts them, prints
  a warning and exits 0, because moOde sends three of them; they will be
  refused once it stops. A bundle that carries one of these, or one of the
  desktop audio settings pibuz never used, lists it as skipped.
- **Codecs other than FLAC and MP3.** Qobuz serves nothing else.


## 2.6.0 — 2026-10-11

### Added

- **`qconnect.volume_mode external`: report the level, don't apply it**
  (issue #3; go-librespot's `external_volume`). The controller's volume is
  accepted and reported everywhere a level is read — back to the controller,
  `/api/now-playing`, the `VolumeChanged` event on `/api/events` and the hook —
  but the samples stay at full scale and no mixer is touched, so an integrator
  that owns the DAC's volume applies it once, through its own curve.
  `POST /api/playback/volume` moves the reported level, and in this mode only
  that. moOde never sets this mode; `software` and `locked` are unchanged.

### Fixed

- **A volume changed on the box now reaches the controller's slider.** A
  `POST /api/playback/volume` (or MPRIS) used to move the level while the
  Qobuz app went on showing the old one. It is reported within ~150 ms, and
  only when the controller does not already show it.
- **A cast whose output device stays busy no longer shows "playing" over
  silence** (issue #2). When another process holds the device past the retry
  window:
  - a device you NAMED is no longer swapped for the system default, which is
    some other output — the track "played" there, its clock running, while the
    DAC in front of you said nothing;
  - the load fails the way a failed stream always did: the controller shows
    that track PAUSED rather than playing, or spinning for 90 s, and a tap on
    play tries the device again. The failure also reaches `/api/status`,
    `/api/events` and the hook, which it silently did not before.
  - The same applies to the other ways a cached-track play could fail
    (no device, a decode or engine failure), which used to leave the previous
    track's state behind — including its audio, for a later resume to replay.

- **A cached track loaded at a position now starts there.** A takeback, or a
  controller resuming a track already in the memory or disk cache mid-way,
  played from 0:00 while the clock and the phone showed the position.
- **A resume that cannot get the device is reported.** Pausing long enough for
  the device to be released, letting another player take it, then pressing
  play left the phone on "playing" over silence; it now shows paused, with the
  device's own error (not a generic one) in `/api/status` and the hook.
- **A seek while paused is kept.** After a pause long enough to release the
  device, a seek was dropped: resume came back at the old position, and the
  phone spun on a paused track.
- **`external` volume applies from boot**, not only once Connect has connected.
- **A mute from the phone is not reported back as volume 0**, which dragged its
  slider to the bottom.
- **`audio.alsa_mixer_device` survives a busy-device retry.** A stream that
  opened on a retry (MPD letting go of the DAC a second late) or through
  plughw lost the configured mixer, and hardware volume used the PCM's.
- `/api/status` no longer reports `qconnect.is_active: true` once the session
  is gone.
- **A cached track that fails to load keeps its length on the phone.** A load
  from the memory or disk cache that failed (a busy device) showed the right
  track, paused, with no duration; a cached track loaded at a position now
  reports its full length rather than what was left of it.
- **`qconnect.*` settings writes report failure.** `pibuz settings set
  qconnect.*` and `pibuz qconnect enable|disable|name` exited 0 for a write
  that never happened; they now exit 1. A write that raced the daemon for the
  settings file waits for it instead of being dropped, and a write on a fresh
  profile, before the data directory exists, creates it instead of being lost.

### Changed

- **Releases publish the source only.** No binaries are built or attached to
  GitHub releases any more; build from source (see the README). The binary
  assets of 2.5.0 and 2.5.1 have been removed.

## 2.5.1 — 2026-09-27

A packaging release: the same code as 2.5.0, under a version no earlier build
could have carried, so installers and moOde pick it up as an upgrade.

### Changed

- Documentation: two comments about CMAF seed discovery and a build-ID example
  in the contributor notes had gone stale.

## 2.5.0 — 2026-09-27

### Changed

- **The CMAF seed is read from the webplayer bundle instead of being compiled
  in.** It used to be a constant in `auth.rs`, carried in the source and in
  every published binary. It is now collected from the live bundle alongside
  `app_id` and the app secrets, which is where it came from in the first
  place, and cached with them under the bundle version.

  The bundle gives the value no label to match on, so extraction cannot
  identify it directly: it scores every 32-hex literal by the CMAF vocabulary
  around it and hands the best few to the client, which settles the question
  by signing a real `session/start` with each in turn — the same
  candidates-plus-probe shape `secret()` has always used. The winner is
  registered for log redaction before it is returned, and the probe runs once
  per process.

  Two practical effects. A seed rotation upstream now resolves itself at the
  next bundle refresh rather than needing a release. And when no candidate
  works — a bundle that hides it, or an extraction that has gone stale —
  playback falls back to the legacy `/track/getFileUrl` path, which needs no
  seed, instead of failing.

- **The disk cache is encrypted, and no longer survives a restart.**
  `~/.cache/qbz/playback/` held playable Hi-Res FLACs: the CMAF path decrypts
  each segment before it assembles, the legacy path downloads plaintext, and
  both landed on the card as-is. Every route into the cache — the streaming
  tee, the straight-to-disk download and an in-memory track spilling out — now
  seals its file with AES-128-CTR.

  The key is generated when the daemon starts and never written down, so the
  cache cannot be read across a restart and the directory is wiped on the way
  up. On moOde that is every renderer toggle, because `stopQobuz()` kills the
  daemon: a toggle now means re-fetching whatever was cached. A key stored
  beside the ciphertext would protect nothing, so this was the trade taken.

  Nothing else changes — same budget (`audio.disk_cache_mb`), same cap
  behaviour, same `audio.cache_to_disk false` if you want no disk at all, and
  the reported cache size still counts audio rather than file bytes.

### Fixed

- Fixed a reproduction path that was broken in 2.5.0.

- **Hi-Res albums no longer drop out and pop on a small board.** Without CMAF,
  every gapless prefetch fell back to a plain download that put the whole next
  track in memory, and then copied it. On a 905 MB Pi playing a 24/192 album,
  that was a 550 MB track held twice: the daemon went 810 MB into swap and the
  playing track dropped out for minutes. The plain download now reads the size
  from `Content-Length` and goes through the same memory/card/skip decision as
  CMAF, with the card copy sealed as always. A successor at a different
  sample rate, which gapless cannot bridge, is not fetched at all.

- **Another account taking over the renderer no longer makes it vanish from
  the new controller.** A takeover stops the old queue for a second or two
  before the new one loads, and the hook script heard that as `stopped`.
  moOde treats `stopped` as the session ending and restarts the renderer, so
  the renderer dropped off the new listener's app mid-session and came back
  about 30 s later. The hook script now hears `stopped` only once it has
  lasted 5 s. SSE and MPRIS still see every state as it happens.

- **A resume after a long pause no longer wedges the renderer until a
  restart.** Pause a cast track for about two hours, press play, and the
  daemon went silent for good: it kept accepting casts from every controller
  and played none of them until the renderer was toggled. The stream's signed
  URL had expired during the pause, and the CDN answered the resume's first
  request with `410 Gone`. The feeder had already finished the download and
  switched off its failure reporting, so it died without telling the buffer.
  The resume's seek then waited for ever, on the audio thread, and every later
  command queued behind it. It was reachable in the first 2.5.0 build, which
  let a finished stream be seeked into again without this protection.

  Three layers now keep it from happening again:
  - The buffer knows when its feeder has gone, however the feeder ends (a
    return, an error, a panic, or being aborted), and fails the wait instead
    of sleeping.
  - Both feeders report every failure, including the ones after the download
    completes.
  - The Qobuz Connect feeder fetches a fresh URL when the old one has expired
    (401/403/410) and carries on. It refuses a URL that now serves a file of a
    different size, since splicing another file's bytes in would decode as
    noise.

  A resume now also prefers the track's copy in the disk cache when it is the
  same file, so it needs no network at all, and a resume that fails says so
  instead of leaving the controller spinning.

- **The CMAF path gets the same treatment.** A segment fetch now:
  - checks the status. An error page used to be handed to the decryptor and
    fail there, with an error that named the decryptor;
  - retries failures in transit;
  - renews an expired URL by re-running the stream setup. The new URL is used
    only if its segment table is identical, since that table is the byte
    index every buffered offset rests on.

- **A brief network failure no longer ends the track.** A connection that
  fails or drops before answering, or an edge returning 500/502/503/504, is
  retried three times (after 0.5 s, 1.5 s and 4 s) before the feeder gives up
  with the reason. It used to give up on the first failure, at a seek, at a
  resume, or when re-opening a body the CDN had closed during a pause.

- **Skip and stop get through while a seek waits on the network.** A seek the
  audio thread runs (a resume, a seek, a cast joined mid-track) gives up as
  soon as a newer play or a stop arrives, instead of holding every command
  behind it through retries and renewals. The track still playing is left
  alone until the new command stops it.

- **A forward seek just past the downloaded part of a track no longer hangs.**
  A seek landing up to 2 MB beyond what had been downloaded, which on a Pi is
  roughly 8-19 s ahead of the playhead, waited for bytes the paused download
  would never fetch. Found while writing tests for the fix above.

- **A refused second start no longer destroys the running daemon's log.**
  `pibuz run` rotated `qbz.log` before checking whether another daemon held the
  lock. moOde starts the daemon twice in quick succession after a watchdog
  restart, so the log of the run that had just failed was lost every time.

- **Single-track albums play over Qobuz Connect** (moodeaudio.org #4660). To
  play the last track of a queue — which a one-track album always is — the
  cloud does not leave `next_track` out of its `SET_STATE`: it sends it with
  `queue_item_id = -1`. The decoder rejected that as a negative id and dropped
  the whole batch, so tapping the album did nothing at all. A negative id in
  either track slot now means "no track there".
- **A cast joined mid-track no longer waits 30 s before it plays.** After the
  resume seek the player waits for a buffer's worth of audio, and it measured
  that from the seek target rather than from where the decoder was. The
  decoder reads on from the target as it lands; once it was a megabyte past,
  the bytes behind it were trimmed, the measure read zero with the window full
  ahead of it, and only the refill's 30 s timeout let playback start. On a
  Pi 3B, a mid-track cast took 35.6 s to first sound before and 5.5 s after.
  What remains is almost all one ranged request to the CDN, which has measured
  a steady ~5 s at a cold offset; that is untouched here.
- **Pausing on the phone, then casting mid-track, no longer plays silence to
  the end of the track** (contributed, #1). A stream opened at a position
  never holds byte 0, so once the download finished the resume found no
  whole-file copy and gave up. It now seeks instead. This shipped in the tree
  before this release without a test; it has one now.
- **pibuz no longer crash-loops when PeppyALSA is on** (moodeaudio.org #4660).
  Turning PeppyALSA on inserts a `softvol` → `meter` plugin chain into the ALSA
  namespace and repoints `_audioout` at it. The `status` endpoint — which
  moOde's watchdog polls every few seconds — asked libasound what every PCM in
  the namespace supported, and libasound answers that question about a plugin
  chain by aborting the process
  (`snd1_pcm_hw_param_get_min: Assertion '!snd_interval_empty(i)' failed`).
  The daemon died within seconds of every start, forever. Plugin PCMs are now
  never probed, and never handed to rodio, which probes them in turn.
  (The `Cannot get card index for Loopback` line above the crash is unrelated
  noise from `trx_send.conf`; it appears on every enumeration.)
- **The daemon no longer asks a plugin chain for a format its VU meter cannot
  read.** With the crash above out of the way, audio played on moOde but the
  PeppyALSA needles sat at zero at any volume. The direct ALSA path offered
  `S24_3LE` first — right for a raw card, where the SMSL-class USB DACs need
  it, but wrong behind a plug layer, which accepts every format, so the first
  entry always won. moOde's `_audioout` is one: with PeppyALSA on it resolves
  to `peppy` (`type plug`) → `softvol_and_peppyalsa` → `peppyalsa` (`type
  meter`) → `_peppyout` → `plughw:0,0`, and softvol's format mask includes
  `S24_3LE`, so the whole chain ran packed. alsa-lib's meter plugin has no S16
  conversion for a packed format (`s16_enable` in `pcm_meter.c`), so the `s16`
  scope peppyalsa reads through was left disabled — silently, because moOde
  patches the abort that would otherwise have followed into a zeroed buffer
  (`alsa_lib_scope_no_abort.patch`). Behind a plug the daemon now leads with
  the widest container a meter can read; a raw card still probes packed 24-bit
  first, and packed 24-bit still outranks 16-bit everywhere, so a packed-only
  DAC cannot lose depth to this. The chosen format is logged with its position
  in the offer list and which regime picked it, and picking an unreadable one
  behind a plug now logs a warning naming the consequence.
  Reasoned from `pcm_meter.c`, moOde's ALSA config and the report, and
  confirmed on hardware by the moOde maintainer: the needles move.
- `status` no longer walks the ALSA namespace on a poll at all: with the ALSA
  backend, `device_present` is answered from `/proc/asound`. Enumerating meant
  resolving every drop-in in `/etc/alsa/conf.d`, and opening the DAC behind
  them, for the life of the daemon.
- ALSA devices report their measured sample rates again. The CPAL lookup was
  keyed on the device's human description rather than its PCM id, so it never
  matched and every card fell back to an assumed ceiling.
- `device_present` is no longer permanently false for PipeWire users. It
  enumerated through CPAL, which on Linux is always the ALSA host and never
  yields the `alsa_output.*` node names the PipeWire backend stores.
- libasound's own messages reach the log with a timestamp. The error handler
  was installed by the first playback, so anything before that — including the
  crash above — went to stderr raw.

### Added

- **`/api/status` reports what the audio thread is doing.** The new
  `audio.command_in_flight` and `audio.command_in_flight_ms` fields name the
  command in progress and how long it has run. `pibuz status` shows a stuck
  thread without `--verbose` and exits 6, and the daemon logs an error once a
  single command has run for 90 s. Until now, a wedged audio thread looked
  healthy in every field.

- A clippy `disallowed-methods` gate on the three cpal/rodio calls that probe a
  PCM's hardware parameters. Each of the 13 call sites now records why its
  device is safe to ask; a new probe cannot be added without that sentence.

## 2.4.1 — 2026-09-16

### Fixed

- `playback.quality` now caps the cast path, not just local playback — on a
  cast-only daemon it was inert. Advertised as a capability and clamped at both
  load seams; read fresh per load.
- The loudness cache no longer panics on a full or read-only card, killing
  playback for the life of the process. It degrades to memory, opens on first
  use, and honors `--profile`; a stale `~/.local/share/qbz/loudness_cache.db`
  can be deleted.
- Signed stream URLs are redacted in logs. They are bearer credentials, and
  `reqwest` errors put them in `pibuz.log`.
- `bump-version.sh` opens the new CHANGELOG section again.
- The 2.4.0 *Removed* entry is corrected: quality did not come from
  `playback.quality`.


## 2.4.0 — 2026-09-15

Renamed to **Pibuz**, binary `pibuz` — update the unit file, everything else
carries over. Streaming is now bounded: on a Pi 3B the held buffer stays at 2.9
MB instead of growing to the whole track, and RSS at 24/96 went ~125 → ~40 MB.

### Renamed

- Binary, crate and unit are `pibuz` / `pibuz.service`; update `ExecStart=`.
- Profile is `~/.config/pibuz` and siblings, but an existing `qbzd` profile is
  still used when absent — same Connect device, same bit-perfect settings.
- `QBZ_*` and `QBZD_*` environment variables are unchanged.
- MPRIS is `org.mpris.MediaPlayer2.pibuz`, not the desktop app's
  `com.blitzfc.qbz`.
- Connect brand and model are `Pibuz`, default name `Pibuz (<hostname>)`, same
  `device_uuid`.

### Changed

- JACK output is off by default, behind the `qbz-audio/jack` feature. Drops the
  `libjack-jackd2-dev` build dependency.
- The disk cache no longer evicts the track being played or staged.
- The streaming buffer is bounded to `audio.stream_window_seconds` (default 8)
  of the track's byte-rate. Hi-Res held 120–220 MB before.
- Gapless works on 512 MB boards when `audio.cache_to_disk` is on.
- The queue prefetch no longer allocates a whole Hi-Res track on a small board.
- `audio.disk_cache_mb` sizes the L2 cache; `auto` is 800 MB, under 100 MB
  refused.
- `audio.memory_cache_mb` accepts up to 4096 MB, was 1024.
- A low-memory board's decoded ring is 4 s, was 2.
- `pibuz status` is a sectioned block, and adds device-open, active-renderer and
  pairing-listener state, plus `memory` and `buffers` under `-v`.
- `/api/status` gained `memory`, `cache`, `buffers` and four `playback.*` keys.
- The cast path reads and writes the cache.
- Gapless arms on spare bandwidth, not on a completed download.
- CMAF playback holds one copy of a track instead of three.
- Gapless defaults agree; the ALSA backend no longer switches it off.

### Removed

- Six settings keys the daemon never read: `audio.quality_fallback_behavior`,
  `.allow_quality_fallback`, `.limit_quality_to_device`,
  `.device_max_sample_rate`, `.sync_audio_on_startup`,
  `playback.show_context_icon`. Setting one gets exit 2; `settings import` still
  accepts them.

  **Correction:** this entry originally claimed quality comes straight from
  `playback.quality`. Not true of the cast path; fixed in 2.4.1.

### Fixed (release)

- A `vX.Y.Z` tag actually publishes a Release. The `.moodeN` tag series is
  retired.
- A tag that disagrees with `Cargo.toml` is rejected; `bump-version.sh --check`
  verifies the tree.
- `QBZD_BUILD_ID` is `PIBUZ_BUILD_ID`, compile-time only; runtime `QBZD_*` names
  are unchanged.

### Fixed

- `qconnect.volume_mode locked` no longer leaves a fixed-output player quiet
  with a slider that cannot raise it.
- `settings set` accepts a value starting with `-`, so
  `audio.normalization_target_lufs -14` can be written.
- `settings import` applies the nine audio keys it reported as applied.
- The daemon raises its own `RLIMIT_RTPRIO`, so the ALSA writer gets
  `SCHED_FIFO` without a systemd unit — how moOde starts it.
- Seeking on a bounded stream works: the header is pinned and discarded regions
  can be re-requested.
- A cast paused and resumed mid-track no longer wedges on a parked feeder.
- A seek reports its position within the track, not the source.
- The disk cache is usable again; its Hi-Res+ gate demanded more than 96 kHz.
- The cast path no longer sends a stale report for the outgoing track.
- A gapless successor whose track was skipped past is discarded, not queued.
- Gapless is no longer refused by a gate keyed on the download being complete.
- A completed stream that could not be promoted keeps its buffer.
- The HTTP client times out on stalls, not on total request time.

## 2.3.0 — 2026-09-13

First release of μqbzd as its own project rather than a fork branch, and the
first with a real-time audio path.

### Added

- **A buffer of decoded audio between the decoder and the DAC.** Until now the
  ALSA hardware ring was the entire jitter budget, and at 44.1 kHz the writer's
  own work quantum was larger than it — a network stall drained the ring
  directly. There is now a lock-free SPSC ring of decoded frames (2 s on a
  low-memory host, 6 s otherwise, `audio.pcm_ring_ms`) with a decode thread that
  is allowed to block and a writer thread that is not.
- **The ALSA writer runs at `SCHED_FIFO`** (`audio.writer_rt_priority`, default
  5, `0` to disable), degrading to normal priority when the host does not grant
  the rlimit. Only that one thread is promoted, and it never blocks on anything
  but the device.
- **`sw_params` is configured** rather than left at alsa-lib defaults:
  `start_threshold = buffer_size` so the DAC does not begin clocking on a nearly
  empty ring, and `avail_min = period_size`. `stop_threshold` is deliberately
  left alone — the bounded drain detects end-of-tail through it.

### Changed

- **The tree is daemon-only.** The Slint desktop UI and everything that served
  it — 14 crates, the vendored Slint/femtovg forks, the flatpak/snap/AUR/gentoo/
  AppImage packaging, the GUI release workflows and the desktop release notes —
  are gone. What remains is `qbzd` plus exactly its dependency closure, 23
  crates. Tracked files went 1418 → 364; the lockfile went 1008 → 627 packages.
- **Standard Cargo layout.** The workspace manifest moved from
  `crates/Cargo.toml` to the repo root, members are `crates/*`, and artifacts
  land in `target/`. Plain `cargo build` / `cargo test` from the root now work.
- **Plain semver.** No more `.moodeN` build suffixes in the version scheme.
  Release tags are `vX.Y.Z` matching `Cargo.toml`. `QBZD_BUILD_ID` still stamps
  a tag's version into the binary at compile time, which is what makes a
  prerelease tag report itself accurately.
- **Release assets renamed** to `muqbzd-<version>-linux-<arch>.tar.gz`, each
  with a `.sha256` beside it. The archive layout is unchanged: one versioned
  directory holding `qbzd`, `qbzd.service`, `completions/` and `README.md`.
- The daemon calls itself μqbzd where it names itself — `qbzd status`,
  `qbzd version`, `--help`, the setup TUI, and the service units it generates.
  `qbzd --version` still prints `qbzd <version>`, which is what installers parse.
- `main` is the trunk and the only branch releases are cut from; CI refuses a
  release tag whose commit is not an ancestor of `main`.
- The workspace is rustfmt-clean, and CI enforces it.

### Fixed

Everything the fork accumulated before it became its own project — Qobuz
Connect handoff and reporting accuracy, HTTP range requests for seek and
resume, gapless prefetch, ALSA clock and buffer handling, and a large memory
footprint reduction — is in this tree. Several of those changes were also sent
to the project this forked from.

- **A seek no longer leaves the buffer latch stuck.** A resume or a seek past
  the download head re-opens the HTTP body at that offset instead of waiting for
  the download to walk there; verified on hardware across three consecutive
  seeks, each settling in ~300 ms.
- **A session that re-attaches into a pause no longer spins for 90 seconds**
  waiting on a buffering latch that nothing would clear.
- The DoP/native-DSD write path uses the same bounded, interruptible write as
  PCM, so a device that stops draining can no longer wedge the audio thread.

### Known issue

The streaming buffer is unbounded in this release: it holds the whole
compressed track, 120–220 MB at Hi-Res. The `max_buffer_bytes` cap present here
only discards bytes *behind* the reader, so it does not bound the buffer, and
enforcing it is expensive. Prefer `audio.streaming_only` on a 512 MB board.
Fixed after 2.3.0 by `audio.stream_window_seconds`.
