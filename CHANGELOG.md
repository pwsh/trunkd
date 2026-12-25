# Changelog

All notable changes to trunkd are recorded here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and versions follow
[Semantic Versioning](https://semver.org/). Until 1.0, minor versions may
change configuration or behaviour; the entry says how.

## [Unreleased]

## [0.4.5] - 2026-12-25

- When Keyup fails briefly, as during a restart, the spool is tried again after 5 seconds instead of
  at the next 30-second drain, so live calls go direct again sooner.
- Stopping trunkd no longer waits for the whole spool to upload. It finishes the calls already
  accepted; the rest stays on disk for the next start.
- An MP3 encoder that fails on a call no longer costs it its audio: the call is uploaded as WAV.
- With `spool_only = true` and no URL, a disk that falls behind no longer drops the oldest waiting
  calls. A call the queue has no room for is written straight to the spool.
- A P25 call longer than the 30 minutes of audio kept is now logged and counted (`calls.truncated`).

## [0.4.4] - 2026-12-23

- Fewer calls are lost on the way to Broadcastify. Its storage closes a connection after 6 idle
  seconds, and an upload sent at that moment failed with `Peer disconnected`. trunkd now stops
  reusing a connection before then, and sends a dropped upload once more on a new one.

## [0.4.3] - 2026-12-22

- With `[uplink] spool_only = true` and no URL, an MP3 encoder that crashes or fails no longer costs
  calls. A crash ended the writer and lost the calls queued behind it; the call is now stored as WAV.
- Dependencies: ureq 3.6, quick-xml 0.43 and windows-sys 0.101. TLS still uses ring, so building needs
  nothing new. MP3 encoding stays on LAME 3.100: 4.1 is no better on speech at 16 kbps and less exact
  at higher bit rates.

## [0.4.2] - 2026-12-22

- A redirect is no longer followed when trunkd sends something. With a login page or another
  redirecting proxy in front of Keyup, the page's `200` counted as "uploaded" and the call was
  deleted. Radio events, event-log archives and Broadcastify uploads had the same fault. A
  redirected call now stays in the spool and is retried. If `[uplink] url` points at an address
  that redirects (such as `http://` to `https://`), set it to the final address: uploads through a
  redirect never worked.
- Old spooled calls are sent as live only after Keyup has refused them as backlog for four hours.
  Time in which Keyup was down, refused the key, or uploads were held no longer counts, so one
  refusal before an outage does not send the whole backlog as live afterwards.
- A spooled call no longer overwrites another with the same system label, talkgroup and start
  millisecond, as two sites of one system on one tuner can produce. The second is stored as
  `<system>_<talkgroup>~2_<start>`. Files spooled by earlier versions are read as before.
- Broadcastify Calls: an upload URL longer than 498 characters is used whole. It was cut short, so
  the call was registered but its audio went nowhere. Signed URLs are logged and reported without
  their query string.
- An MP3 encoder that keeps crashing no longer costs the calls still queued when the upload thread
  gives up; they are spooled as WAV.
- A ppm correction pushed at the moment automatic ppm retunes a tuner no longer cancels that
  retune (tuners without hardware frequency correction).
- Dependencies updated within their compatible versions. ureq stays below 3.6, which would add a
  second cryptography library to build.

## [0.4.1] - 2026-12-19

- A call spooled because the upload queue was full could be lost when the uplink thread removed
  its still empty date directory at that moment. The two now take turns.

## [0.4.0] - 2026-12-19

Tagged without binaries: its Windows build failed a test. Use 0.4.1.


- The free-space floor (`spool_min_free_bytes`) no longer empties the spool when that could not
  reach the floor, as when something else filled the disk. The calls are kept, an error is
  logged (also at startup, then hourly), and `uplink.spool_floor_unreachable` reads 1.
- Spooling a call no longer walks the whole spool directory. Between the 30 s sweeps the cap and
  the floor may be overrun by 1/64.
- Spooled files are synced to disk before they are renamed into place, and the directory after,
  so a power cut cannot leave an empty call behind. A failed sync is logged and counted
  (`uplink.spool_sync_failures`); the call is still kept.
- A call Keyup refuses (`incomplete call data: …`) is moved to `spool/quarantine/`, live or
  spooled, instead of being deleted. So is a spooled call with an unparseable sidecar or an
  empty audio file. A spooled call whose audio cannot be read waits for the next drain instead
  of being sent without it.
- Audio without a sidecar and `.tmp` files, left in the spool by a crash, are quarantined after an
  hour. They used to stay on disk for good, outside the cap. Deleting a call removes its sidecar
  first, so a crash part-way cannot leave one to be sent without audio.
- Spooled audio is uploaded under the format it was written in, so changing `audio_format` with
  calls in the spool no longer mislabels them.
- A spooled call that started over an hour ago is uploaded as `priority=backlog`, after the
  recent ones, so a long outage no longer floods Keyup's live queue. Keyup transcribes such
  calls after live traffic and does not export them. A `429` for a backlog call pauses only the
  backlog, not live uploads. If Keyup keeps refusing them, old calls go up as live after four
  hours, or at once when they fill half of `spool_cap_bytes`, rather than be evicted. A call
  stamped before 2000 or in the future, by a recorder with a wrong clock, always goes up live.
- A panic on the call thread or the uplink thread no longer leaves a recorder that looks healthy
  and records nothing. The thread restarts in place; if it keeps panicking, trunkd exits with
  status 1 and the service manager restarts it. The call being uploaded is kept. New counters: `calls.thread_panics`,
  `calls.queue_disconnected`, `uplink.worker_panics`.

- serde_json 1.0.156 or later, for RUSTSEC-2026-0659. trunkd does not use the affected kind of map.

## [0.3.1] - 2026-11-24

- Documentation: AM channels are recorded (the example config, the start-up checks and the
  architecture status still said AM was skipped).

## [0.3.0] - 2026-11-24

- `scripts/linux/trunkd-watch.sh` with a two-minute timer: ntfy alerts, sent once when a
  problem appears and once when it clears, for disk space, services, failed oneshots, clock
  sync, and through the panel P25 tuner lock, device units, sample overflow and upload
  backlog. It also covers Proxmox storage, thin pools and containers.
- `update-trunkd.sh` verifies lock on P25 site tuners only; a tuner that carries analog
  channels alone has nothing to lock, so an update on such a box no longer rolls back.
- `scripts/linux/update-trunkd.sh` with a systemd service and daily timer: unattended
  updates on Linux, from the latest published GitHub release (checksum-verified) or a git ref
  built locally. Triggered by a version bump or by every new commit. Each run pre-flights the
  live config with the new binary, verifies that the site tuners lock after the restart, and
  rolls back if they do not. See `scripts/linux/README.md`.
- docs/install-linux.md: reaching the panel on a headless box or container.
- Conventional AM channels (`[[channel]] mode = "am"`, e.g. airport towers and CTAFs in
  the 118–137 MHz airband) are recorded instead of skipped: envelope detector with a
  carrier-tracking AGC, same squelch and call segmentation as NBFM, no tone gate. Uploads
  carry `mode=am`, `decoder=AM` and no `peakDeviationHz`. `trunkd import-sdrtrunk` now gives
  AM channels a tuner that hears them, like NBFM.
- `[server] auth` chooses which panel requests need a token: `changes` keeps reads open
  and requires the token for buttons only, `none` opens buttons to the network, `loopback`
  and `token` name the two existing rules. The default, `auto`, is the previous behaviour.

## [0.2.2] - 2026-11-11

- Direct Broadcastify Calls upload no longer sends conventional `[[channel]]`
  calls: Broadcastify Calls accepts trunked-system calls only, and in the
  default every-group-call mode the analog calls went up too. They are now
  always `skipped` (`conventional channel (not a trunked call)`), whatever the
  talkgroup list says, counted as `broadcastify.skipped_conventional` (panel:
  `skipped_conventional`) and logged once per channel. P25 uploads are
  unchanged.
- Release archives include the systemd unit and its README (Linux) and an SDR
  runtime note (Windows). Public documentation edited for outside readers.

## [0.2.1] - 2026-11-11

- Tests: temp-directory paths in test configs are TOML literal strings, so the
  Windows test run (and the release build) no longer fails on backslashes.

## [0.2.0] - 2026-11-11

- Analog NBFM conventional channels (`[[channel]]`): cut from a tuner's
  capture by the same channelizer as the P25 sites, so a tuner can carry a
  site and channels or channels alone. CTCSS (50 tones) and DCS (104 codes,
  either polarity) tone squelch or carrier squelch, a dB power squelch with
  attack/hang timing, kerchunk filtering and long-call splitting. Calls upload
  as group calls with `mode`, `decoder`, `tone`, `toneDetected`,
  `squelchReason` and signal measurements; `trunkd import-sdrtrunk` carries a
  playlist's NBFM channels across. AM channels are parsed and skipped with a
  warning.
- Replaying several IQ files in step no longer lets the first reader run ahead
  before its peers join.

## [0.1.0] - 2026-11-11

First public release.

- P25 Phase 1 recorder: C4FM and LSM (CQPSK simulcast) demodulation, control
  channel following, voice channel recording, and IMBE decoding through a
  sample-exact Rust port of JMBE.
- One wideband SDR per site (HackRF through `hackrf_transfer`; Airspy, RTL-SDR
  and others through SoapySDR) with several sites or tuners per recorder.
- Calls upload as MP3 to Keyup, or to any server that accepts the
  Rdio-Scanner multipart upload, with an offline spool. Optional direct
  Broadcastify Calls upload, off by default and switched from Keyup.
- Local control panel, health monitor, and an authenticated UDP link between
  recorders.
- Linux and Windows builds. Licensed GPL-3.0-or-later; see `NOTICE.md`.
