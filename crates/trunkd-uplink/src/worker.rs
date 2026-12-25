// SPDX-License-Identifier: GPL-3.0-or-later
//! The single uplink worker thread: drain the queue, POST, spool, retry.
//!
//! # Staying live while Keyup is slow or down
//!
//! One POST can take up to [`UplinkConfig::timeout`], and the worker is a
//! single thread. Three things keep a slow or unreachable Keyup from costing
//! calls:
//!
//! * **The circuit.** A live call that fails with a transport error, a
//!   timeout, a 408 or a 5xx opens it; while it is open, live calls go
//!   straight to the spool without a request, so they no longer wait behind a
//!   timeout each. The next drain pass is the probe: any call Keyup accepts
//!   closes it again, and live calls go direct once more.
//! * **The overflow spool.** A call the submit queue has no room for is
//!   spooled on the submitting thread ([`Overflow`]) instead of being dropped.
//! * **No head-of-line blocking.** The drain moves past a spooled call that
//!   fails while Keyup is accepting others, retries it at the back of later
//!   passes, and after [`QUARANTINE_AFTER`] such failures with the same answer
//!   moves it to `<spool>/quarantine/` ([`Spool::quarantine`]).

use std::collections::{HashMap, HashSet};
use std::panic::{catch_unwind, resume_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use trunkd_call::{encode_audio, encode_wav, AudioFormat, FinishedCall};
use trunkd_core::chan::BoundedReceiver;
use trunkd_core::{Metric, Metrics};
use trunkd_supervisor::{restart_on_panic, ThreadEnd};

use crate::disk::{FloorAlarm, Sweep};
use crate::spool::{call_from_sidecar, Spool, SpoolEntry};
use crate::UplinkConfig;

/// Longest the worker waits on an empty queue before looking at its timers.
///
/// The worker owes the spool a drain pass on a timer, so it cannot block on
/// `recv` forever; it waits with a timeout instead, which still wakes the
/// moment a call arrives. It used to nap 25 ms between polls (~40 wakeups a
/// second while idle); the wait is now also cut short by the next drain.
const IDLE_POLL: Duration = Duration::from_millis(500);

/// Connect timeout, separate from (and never longer than) the whole-request
/// [`UplinkConfig::timeout`]: an unreachable host is known within seconds,
/// while a large call over a slow link still gets the full budget to upload.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);

/// A spooled call is quarantined after this many failed drain attempts with
/// the same answer, each made while Keyup was accepting other calls.
pub(crate) const QUARANTINE_AFTER: u32 = 5;

/// A drain pass that is getting calls through still gives up after this many
/// failures in a row: past that the endpoint itself is the likelier problem.
const DRAIN_MAX_CONSECUTIVE_FAILURES: u32 = 3;

/// A spooled call that started longer ago than this goes up as `backlog`.
///
/// Keyup treats the class as "archive, not news": it never announces a page
/// for a backlog call and never exports one, and it transcribes it after live
/// traffic. Live calls get a page announced up to 30 minutes after they start
/// and are exported up to 60 (`EXPORT_MAX_AGE_MINUTES`), so a shorter limit
/// here would cost a call drained after a brief outage both of those.
const BACKLOG_AFTER_MS: i64 = 60 * 60 * 1000;

/// The earliest start time Keyup believes: 2000-01-01T00:00:00Z.
const MIN_CALL_MS: i64 = 946_684_800_000;

/// Old calls go up as live once Keyup has refused every backlog call for this
/// long.
///
/// Until then they exist only on this recorder. Four hours is longer than an
/// operator's pause for maintenance or a backlog queue working itself off, and
/// far shorter than the days a spool takes to reach its cap.
const BACKLOG_REFUSED_LIMIT: Duration = Duration::from_secs(4 * 60 * 60);

/// How soon the spool is tried again after Keyup starts failing.
///
/// A restart behind a proxy answers a call or two with a 502; without this,
/// every live call then waits for the next regular drain. One early try only:
/// against a Keyup that hangs, each try costs a whole request timeout.
const EARLY_PROBE: Duration = Duration::from_secs(5);

/// Every counter the uplink publishes, resolved once at startup.
#[derive(Clone)]
pub(crate) struct UplinkMetrics {
    pub uploaded: Metric,
    pub duplicates: Metric,
    pub failed: Metric,
    pub spooled: Metric,
    pub spool_bytes: Metric,
    pub spool_evicted: Metric,
    pub disk_free_bytes: Metric,
    pub queue_dropped: Metric,
    pub spooled_on_pressure: Metric,
    pub quarantined: Metric,
    pub circuit_open: Metric,
    pub floor_unreachable: Metric,
    pub worker_panics: Metric,
    pub sync_failures: Metric,
}

impl UplinkMetrics {
    pub(crate) fn new(metrics: &Metrics) -> Self {
        UplinkMetrics {
            uploaded: metrics.counter("uplink.uploaded"),
            duplicates: metrics.counter("uplink.duplicates"),
            failed: metrics.counter("uplink.failed"),
            spooled: metrics.counter("uplink.spooled"),
            spool_bytes: metrics.gauge("uplink.spool_bytes"),
            spool_evicted: metrics.counter("uplink.spool_evicted"),
            disk_free_bytes: metrics.gauge("uplink.disk_free_bytes"),
            queue_dropped: metrics.counter("uplink.queue_dropped"),
            spooled_on_pressure: metrics.counter("uplink.spooled_on_pressure"),
            quarantined: metrics.counter("uplink.spool_quarantined"),
            circuit_open: metrics.gauge("uplink.circuit_open"),
            floor_unreachable: metrics.gauge("uplink.spool_floor_unreachable"),
            worker_panics: metrics.counter("uplink.worker_panics"),
            sync_failures: metrics.counter("uplink.spool_sync_failures"),
        }
    }
}

/// What the server said about one call.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Attempt {
    /// Stored. `Call imported successfully.`
    Uploaded,
    /// Already had it. `duplicate call rejected` — a success, not an error.
    Duplicate,
    /// One of Keyup's documented refusals of the call itself
    /// (`incomplete call data: …`, a backlog push's `no_call_time`): the same
    /// bytes will not be accepted as they are. Logged and quarantined at once,
    /// live or spooled: the same words also cover a wrong clock and a fault on
    /// Keyup's side, so they are never a reason to delete a call.
    Permanent(String),
    /// `invalid key` / HTTP 401 / 403. A configuration error; the call is
    /// spooled and the uplink backs off rather than hammering the endpoint.
    Auth(String),
    /// Transport failure, timeout, 408 or 5xx: Keyup is down, hung or
    /// overloaded. Spool and retry; a live one opens the circuit.
    Retry(String),
    /// Any other answer — a 404/405 from a proxy mid-deploy, 409, 413, 422, a
    /// 3xx — whose meaning for *this* call nobody documented. Not known to be
    /// permanent, so it is spooled and retried like [`Attempt::Retry`]; a
    /// spooled call that keeps getting it while others go through is
    /// quarantined, not deleted.
    Rejected(String),
    /// Keyup's flow control said no for now (`429` queue full or `507` disk
    /// full) and named a `Retry-After`. Spool, and pause uploads that long.
    Throttled(Duration),
    /// Uploads are held (`spool_only`). Not an answer from anyone: the call
    /// was spooled (live) or left where it was (drain) without a request.
    Held,
}

/// Bounds for a server-supplied `Retry-After`; used when it is absent or silly.
const THROTTLE_MIN: Duration = Duration::from_secs(5);
const THROTTLE_MAX: Duration = Duration::from_secs(600);
const THROTTLE_DEFAULT: Duration = Duration::from_secs(30);

/// Map an HTTP status and body onto an [`Attempt`].
#[cfg(test)]
pub(crate) fn classify(status: u16, body: &str) -> Attempt {
    classify_with_retry_after(status, body, None)
}

/// The one place an answer from the call-upload endpoint becomes a decision.
///
/// Keyup answers with literal bodies (`app.api.call_upload`, docs/RECORDERS.md),
/// and only the answers that mean Keyup has the call delete it here:
///
/// | status | body | [`Attempt`] | the call |
/// |---|---|---|---|
/// | 429, 507 | any | `Throttled` (`Retry-After`, clamped 5–600 s) | spooled, uploads pause |
/// | 401, 403 | any | `Auth` | spooled, uploads back off |
/// | any | `invalid key` | `Auth` | spooled, uploads back off |
/// | 200, 400 | `incomplete call data: …` | `Permanent` | quarantined |
/// | 400 | JSON `"error": "no_call_time"` | `Permanent` | quarantined |
/// | 2xx | `duplicate call rejected` | `Duplicate` | deleted (Keyup has it) |
/// | 2xx | anything else | `Uploaded` | deleted (Keyup has it) |
/// | 408, 5xx | any | `Retry` | spooled; a live one opens the circuit |
/// | anything else (other 4xx, 3xx) | any | `Rejected` | spooled; quarantined if it keeps failing alone |
///
/// Transport errors and timeouts never reach this function; they are `Retry`.
pub(crate) fn classify_with_retry_after(
    status: u16,
    body: &str,
    retry_after_secs: Option<u64>,
) -> Attempt {
    let b = body.trim();
    if status == 429 || status == 507 {
        let wait = retry_after_secs
            .map(Duration::from_secs)
            .unwrap_or(THROTTLE_DEFAULT)
            .clamp(THROTTLE_MIN, THROTTLE_MAX);
        return Attempt::Throttled(wait);
    }
    if status == 401 || status == 403 || b.eq_ignore_ascii_case("invalid key") {
        return Attempt::Auth(b.to_owned());
    }
    // Sent with 200 by the sdrtrunk-probe path and 400 for a missing audio
    // part; either way the call as posted will never be accepted. Only
    // Keyup's own statuses: the same words behind a proxy's 404 are not its.
    if matches!(status, 200 | 400)
        && (b.starts_with("incomplete call data") || json_error(b) == Some("no_call_time"))
    {
        return Attempt::Permanent(b.to_owned());
    }
    match status {
        200..=299 if b.contains("duplicate call rejected") => Attempt::Duplicate,
        200..=299 => Attempt::Uploaded,
        408 | 500..=599 => Attempt::Retry(format!("HTTP {status}: {b}")),
        _ => Attempt::Rejected(format!("HTTP {status}: {b}")),
    }
}

/// The `"error"` of a JSON refusal body, when it is one.
fn json_error(body: &str) -> Option<&'static str> {
    if !body.starts_with('{') {
        return None;
    }
    let v: serde_json::Value = serde_json::from_str(body).ok()?;
    match v.get("error")?.as_str()? {
        "no_call_time" => Some("no_call_time"),
        _ => None,
    }
}

/// The format a spooled audio file was written in, by its extension: the
/// configured format may have changed since. `None` for one trunkd never writes.
fn spooled_format(audio: &Path, current: AudioFormat) -> Option<AudioFormat> {
    match audio.extension()?.to_str()? {
        "wav" => Some(AudioFormat::Wav),
        "mp3" => Some(match current {
            AudioFormat::Mp3 { .. } => current,
            AudioFormat::Wav => AudioFormat::default(),
        }),
        _ => None,
    }
}

/// What "the same answer" means when counting a spooled call's failures: the
/// status for an HTTP answer, one bucket for every transport failure (whose
/// wording varies from one timeout to the next).
fn answer_signature(msg: &str) -> &str {
    match msg.strip_prefix("HTTP ") {
        Some(rest) => rest.split(':').next().unwrap_or(rest),
        None => "transport",
    }
}

fn in_future(until: Option<Instant>) -> bool {
    until.is_some_and(|u| u > Instant::now())
}

/// Read one file of a spooled call; `None` means "skip the call this pass".
/// A file that vanished (evicted, or swept up by an operator) is no news;
/// anything else is worth a line.
fn read_spooled(path: &Path) -> Option<Vec<u8>> {
    match std::fs::read(path) {
        Ok(bytes) => Some(bytes),
        Err(e) => {
            if e.kind() != std::io::ErrorKind::NotFound {
                tracing::warn!(path = %path.display(), error = %e, "cannot read a spooled call; leaving it for the next drain");
            }
            None
        }
    }
}

/// A spooled call's failed drain attempts, remembered by the worker.
///
/// In memory only: a restart gives every entry a fresh count, which costs a
/// poisoned entry at most [`QUARANTINE_AFTER`] more attempts.
#[derive(Debug)]
struct EntryFailures {
    /// [`answer_signature`] of the last failure.
    signature: String,
    /// Failures with that answer while Keyup was accepting other calls.
    count: u32,
}

/// The call's audio and the format it is really in: `format`, or WAV when that
/// encoder fails or panics. `None` for a call with no samples, which is an
/// encrypted one: Keyup refuses a clear call that arrives without audio.
fn encode_or_wav(call: &FinishedCall, format: AudioFormat) -> (Option<Vec<u8>>, AudioFormat) {
    if call.pcm.is_empty() {
        return (None, format);
    }
    let encoded = catch_unwind(AssertUnwindSafe(|| {
        #[cfg(test)]
        assert_ne!(call.talkgroup, tests::PANIC_ENCODER_TALKGROUP, "injected");
        encode_audio(&call.pcm, format)
    }));
    match encoded {
        Ok(Ok((bytes, _, _))) => return (Some(bytes), format),
        Ok(Err(e)) => {
            tracing::error!(call = %call.audio_stem(), error = %e, "audio encode failed; keeping the call as WAV");
        }
        Err(_) => {
            tracing::error!(call = %call.audio_stem(), "the audio encoder panicked; keeping the call as WAV");
        }
    }
    (Some(encode_wav(&call.pcm)), AudioFormat::Wav)
}

/// Spools a call the submit queue has no room for, on the submitting thread.
///
/// The queue is deliberately small (it holds decoded PCM), and a worker stuck
/// in one slow POST lets it fill. Dropping the overflow was the old answer;
/// the spool is durable and bounded, so the call goes there instead and the
/// next drain uploads it. Costs the submitting thread one encode and two file
/// writes, only while the worker is behind. The cap and the floor are enforced
/// by the worker's next sweep, not here: a sweep walks the whole spool.
///
/// An overflowed call skips its live Broadcastify attempt (the drain never
/// makes one); Broadcastify is a live feed and the call is no longer live.
#[derive(Clone)]
pub(crate) struct Overflow {
    pub spool: Spool,
    pub format: AudioFormat,
    pub metrics: UplinkMetrics,
}

impl Overflow {
    /// Spool `call`; false when it could not be written (and is lost).
    ///
    /// A panicking encoder must not reach the caller, which is a call thread or
    /// the last chance the queued calls have: see [`encode_or_wav`].
    pub(crate) fn store(&self, call: &FinishedCall, why: &str) -> bool {
        let (audio, format) = encode_or_wav(call, self.format);
        match self.spool.store(call, audio.as_deref(), format.extension()) {
            Ok(bytes) => {
                self.metrics.spooled.inc();
                self.metrics.spooled_on_pressure.inc();
                tracing::warn!(call = %call.audio_stem(), bytes, reason = why, "call spooled for retry");
                true
            }
            Err(e) => {
                self.metrics.failed.inc();
                self.metrics.queue_dropped.inc();
                tracing::error!(call = %call.audio_stem(), error = %e, "could not spool an overflowing call; it is lost");
                false
            }
        }
    }
}

pub(crate) struct Worker {
    cfg: UplinkConfig,
    agent: ureq::Agent,
    /// Direct-to-Broadcastify delivery, run for a freshly finished call just
    /// before it is POSTed to Keyup. Built for every run; it decides nothing
    /// until keyup pushes a block.
    broadcastify: crate::broadcastify::BroadcastifyUploader,
    spool: Spool,
    metrics: UplinkMetrics,
    /// Set while an `invalid key` backoff is in force.
    auth_backoff_until: Option<Instant>,
    /// Set while Keyup's flow control has asked us to wait (`429`/`507`).
    throttle_until: Option<Instant>,
    /// The same for a refusal of a `backlog` call, which pauses only those:
    /// Keyup refuses backlog early and often while it still takes live calls.
    backlog_throttle_until: Option<Instant>,
    /// When Keyup began refusing backlog calls, if it has taken none since.
    /// Cleared when Keyup fails, refuses the key, or uploads are held: a Keyup
    /// that is not asked is not refusing, and it may well take the backlog
    /// when it is back.
    backlog_refused_since: Option<Instant>,
    /// [`BACKLOG_REFUSED_LIMIT`]; a field so a test need not wait for hours.
    backlog_refusal_limit: Duration,
    /// Old calls are going up as live: see [`Worker::choose_backlog_class`].
    backlog_as_live: bool,
    /// The key error is logged once per backoff window, not once per call.
    auth_logged: bool,
    /// True once the producer side is gone; the loop finishes and exits.
    disconnected: bool,
    /// Open while Keyup is failing: live calls go straight to the spool.
    circuit_open: bool,
    /// Set when the circuit opens: when to drain ahead of the timer, once
    /// ([`EARLY_PROBE`]).
    probe_at: Option<Instant>,
    /// Calls Keyup has accepted (stored or duplicate) since start, live or
    /// drained — the "Keyup is taking calls" evidence a quarantine needs.
    accepted: u64,
    /// [`Worker::accepted`] at the end of the previous drain pass.
    accepted_at_last_pass: u64,
    /// Spooled calls whose last drain attempt failed, by sidecar path. They
    /// are retried after every other entry.
    failures: HashMap<PathBuf, EntryFailures>,
    /// Says so when the volume is under its floor and the spool is not why.
    floor_alarm: FloorAlarm,
    /// The spooled call the drain is working on. Still set after a panic, it
    /// names the call that caused it.
    in_hand: Option<SpoolEntry>,
}

impl Worker {
    pub(crate) fn new(cfg: UplinkConfig, spool: Spool, metrics: UplinkMetrics) -> Self {
        let broadcastify = crate::broadcastify::BroadcastifyUploader {
            state: cfg.broadcastify.clone(),
            http: Box::new(crate::broadcastify::Agents::new()),
            instance_id: cfg.instance_id.clone(),
            keyup_token: cfg.api_key.clone(),
            keyup_url: cfg.url.clone(),
            format: cfg.audio_format,
        };
        let agent = ureq::Agent::new_with_config(
            crate::http::agent_config()
                .timeout_global(Some(cfg.timeout))
                .timeout_connect(Some(CONNECT_TIMEOUT.min(cfg.timeout)))
                // The contract is carried in the body of a 401 and a 4xx, so
                // statuses must arrive as responses, not as errors.
                .http_status_as_error(false)
                // Followed, a login proxy's redirect becomes a GET of a page
                // that answers 200, and the call would count as uploaded.
                .max_redirects(0)
                .user_agent("trunkd")
                .build(),
        );
        Worker {
            cfg,
            agent,
            broadcastify,
            spool,
            metrics,
            throttle_until: None,
            backlog_throttle_until: None,
            backlog_refused_since: None,
            backlog_refusal_limit: BACKLOG_REFUSED_LIMIT,
            backlog_as_live: false,
            auth_backoff_until: None,
            auth_logged: false,
            disconnected: false,
            circuit_open: false,
            probe_at: None,
            accepted: 0,
            accepted_at_last_pass: 0,
            failures: HashMap::new(),
            floor_alarm: FloorAlarm::default(),
            in_hand: None,
        }
    }

    /// The worker thread: [`Worker::run`], restarted if it panics.
    ///
    /// When it keeps panicking, the queued calls go to the spool and the
    /// thread ends. [`crate::KeyupUplink::is_alive`] says so, and the recorder
    /// exits for the service manager to restart.
    pub(crate) fn run_restarting(mut self, rx: BoundedReceiver<FinishedCall>, overflow: &Overflow) {
        let panics = self.metrics.worker_panics.clone();
        let end = restart_on_panic("trunkd-uplink", &panics, || self.run(&rx));
        if end == ThreadEnd::GaveUp {
            while let Ok(call) = rx.try_recv() {
                // Each on its own: one call must not cost the rest.
                let stored = catch_unwind(AssertUnwindSafe(|| {
                    overflow.store(&call, "uplink worker gone")
                }));
                if stored.is_err() {
                    self.metrics.failed.inc();
                    self.metrics.queue_dropped.inc();
                    tracing::error!(call = %call.audio_stem(), "spooling a queued call panicked; it is lost");
                }
            }
        }
    }

    /// Run until the queue's sender is dropped.
    fn run(&mut self, rx: &BoundedReceiver<FinishedCall>) {
        if let Some(entry) = self.in_hand.take() {
            self.quarantine(&entry, "the uplink worker panicked on it");
        }
        self.sweep_spool();
        let mut next_drain = Instant::now() + self.cfg.drain_interval;
        loop {
            if let Some(at) = self.probe_at.take() {
                next_drain = next_drain.min(at);
            }
            if Instant::now() >= next_drain {
                self.drain(rx);
                // On the timer, not only after a store: the volume can fill up
                // from something that is not this process, and a spool that is
                // never written to would otherwise never be re-examined.
                self.sweep_spool();
                next_drain = Instant::now() + self.cfg.drain_interval;
            }
            let wait = next_drain
                .saturating_duration_since(Instant::now())
                .min(IDLE_POLL);
            match rx.recv_wait(wait) {
                Ok(call) => self.handle(call),
                Err(trunkd_core::chan::RecvTimeoutError::Timeout) => {
                    if self.disconnected {
                        break;
                    }
                }
                Err(trunkd_core::chan::RecvTimeoutError::Disconnected) => break,
            }
        }
        tracing::debug!("uplink worker stopped");
    }

    /// [`Worker::upload_live`], keeping the call if that panics: it exists
    /// nowhere else yet. The panic then goes on to restart the worker.
    ///
    /// The spool gives the call one more try. A call that panics the drain too
    /// is quarantined ([`Worker::run`]), so it cannot loop.
    fn handle(&mut self, mut call: FinishedCall) {
        let outcome = catch_unwind(AssertUnwindSafe(|| self.upload_live(&mut call)));
        let Err(panic) = outcome else {
            return;
        };
        if !self.spool.holds(&call) {
            // WAV whatever the config says: the MP3 encoder may be what
            // panicked.
            let audio = (!call.pcm.is_empty()).then(|| encode_wav(&call.pcm));
            match self.spool.store(&call, audio.as_deref(), "wav") {
                Ok(_) => {
                    self.metrics.spooled.inc();
                    tracing::warn!(call = %call.audio_stem(), "the uplink worker panicked on a live call; spooled for one retry");
                }
                Err(e) => {
                    self.metrics.failed.inc();
                    tracing::error!(call = %call.audio_stem(), error = %e, "the uplink worker panicked on a live call and could not spool it; it is lost");
                }
            }
        }
        resume_unwind(panic);
    }

    /// Encode, offer to Broadcastify, upload to Keyup, and spool one freshly
    /// finished call.
    fn upload_live(&mut self, call: &mut FinishedCall) {
        let (audio, format) = encode_or_wav(call, self.cfg.audio_format);
        // Broadcastify first, and exactly once: the verdict rides along on the
        // Keyup push below, and is written into the sidecar if that push has to
        // be spooled — so a retry days later never re-registers the call.
        // Bounded by the module's own timeouts (~12 s worst case), on this
        // thread, never on a DSP one.
        if call.broadcastify.is_none() {
            let now_ms = trunkd_core::Timestamp::now().unix_millis();
            // Broadcastify takes the configured format only, never the WAV
            // fallback.
            let offered = audio.as_deref().filter(|_| format == self.cfg.audio_format);
            call.broadcastify =
                self.broadcastify
                    .attempt(call, offered, self.cfg.hold.is_held(), now_ms);
        }
        self.deliver(call, audio.as_deref(), format, true, false);
    }

    /// Upload one call, spooling it if that is the right answer.
    ///
    /// `spool_on_failure` is false when the call *came from* the spool: it is
    /// already on disk and must not be written twice. `format` is what `audio`
    /// is encoded as. `backlog` sends the call in Keyup's backlog class.
    fn deliver(
        &mut self,
        call: &FinishedCall,
        audio: Option<&[u8]>,
        format: AudioFormat,
        spool_on_failure: bool,
        backlog: bool,
    ) -> Attempt {
        // Uploads held (`spool_only`, or a runtime hold from keyup or the
        // panel): the call goes to disk without a socket being opened. Checked
        // before every other gate, because a held uplink is not a failure and
        // must not start an auth backoff or a throttle window it would then
        // have to wait out after the hold is released.
        if self.cfg.hold.is_held() {
            if spool_on_failure {
                self.spool_call(call, audio, format, "uploads held");
            }
            return Attempt::Held;
        }
        if self.in_auth_backoff() {
            if spool_on_failure {
                self.spool_call(call, audio, format, "backing off after an invalid key");
            }
            return Attempt::Auth("backing off".to_owned());
        }
        if let Some(until) = self.throttle_until {
            let now = Instant::now();
            if until > now {
                if spool_on_failure {
                    self.spool_call(call, audio, format, "Keyup flow control: waiting");
                }
                return Attempt::Throttled(until - now);
            }
            self.throttle_until = None;
        }
        // Keyup is failing: a live call would only wait out another timeout
        // before landing in the spool anyway. The drain is the probe.
        if self.circuit_open && spool_on_failure {
            self.metrics.spooled_on_pressure.inc();
            self.spool_call(
                call,
                audio,
                format,
                "Keyup is failing; spooled without an attempt",
            );
            return Attempt::Retry("Keyup is failing".to_owned());
        }

        let attempt = self.post(call, audio, format, backlog);
        match &attempt {
            Attempt::Uploaded => {
                self.accepted += 1;
                self.close_circuit();
                self.metrics.uploaded.inc();
                // Debug, as is the duplicate below: the call thread's "call
                // ended" line already records every call at info, the status
                // line carries the upload counts, and a failure warns. The
                // success lines (these two and Broadcastify's) were 18 % of the
                // laptop's log text on 2026-09-18.
                tracing::debug!(
                    call = %call.audio_stem(),
                    talkgroup = call.talkgroup,
                    duration_s = call.duration_s(),
                    "call uploaded"
                );
            }
            Attempt::Duplicate => {
                self.accepted += 1;
                self.close_circuit();
                self.metrics.duplicates.inc();
                tracing::debug!(call = %call.audio_stem(), "duplicate call rejected by Keyup");
            }
            Attempt::Permanent(msg) => {
                // Keyup read the call and answered: it is up.
                self.close_circuit();
                self.metrics.failed.inc();
                tracing::error!(call = %call.audio_stem(), reason = %msg, "Keyup refused the call for good");
                if spool_on_failure {
                    self.quarantine_live(call, audio, format);
                }
            }
            Attempt::Auth(msg) => {
                self.begin_auth_backoff(msg);
                if spool_on_failure {
                    self.spool_call(call, audio, format, msg);
                }
            }
            Attempt::Retry(msg) => {
                if spool_on_failure {
                    // Whether a *spooled* call's failure means Keyup is down
                    // is the drain's call; it knows what else got through.
                    self.open_circuit(msg);
                    self.spool_call(call, audio, format, msg);
                } else {
                    tracing::warn!(call = %call.audio_stem(), reason = %msg, "spooled call still failing");
                }
            }
            Attempt::Rejected(msg) => {
                if spool_on_failure {
                    self.spool_call(call, audio, format, msg);
                } else {
                    tracing::warn!(call = %call.audio_stem(), reason = %msg, "spooled call refused again");
                }
            }
            Attempt::Throttled(wait) if backlog => {
                // An answer, so Keyup is up: live calls must not wait for a
                // backlog slot to prove it.
                self.close_circuit();
                tracing::info!(
                    wait_s = wait.as_secs(),
                    "Keyup is not taking backlog calls now; they wait in the spool, live uploads continue"
                );
                self.backlog_throttle_until = Some(Instant::now() + *wait);
            }
            Attempt::Throttled(wait) => {
                if self.throttle_until.is_none_or(|u| u <= Instant::now()) {
                    tracing::warn!(
                        wait_s = wait.as_secs(),
                        "Keyup flow control refused the upload; pausing uploads"
                    );
                }
                self.throttle_until = Some(Instant::now() + *wait);
                if spool_on_failure {
                    self.spool_call(call, audio, format, "Keyup flow control: queue full");
                }
            }
            Attempt::Held => {}
        }
        attempt
    }

    fn open_circuit(&mut self, reason: &str) {
        if !self.circuit_open {
            tracing::warn!(
                reason = %reason,
                "Keyup is failing; live calls go straight to the spool until a drain gets one through"
            );
            self.circuit_open = true;
            self.probe_at = Some(Instant::now() + EARLY_PROBE);
            self.backlog_refused_since = None;
            self.metrics.circuit_open.set(1);
        }
    }

    fn close_circuit(&mut self) {
        if self.circuit_open {
            tracing::info!("Keyup is answering again; live calls go direct");
            self.circuit_open = false;
            self.probe_at = None;
            self.metrics.circuit_open.set(0);
        }
    }

    /// One POST. Transport failures are retryable by definition.
    fn post(
        &self,
        call: &FinishedCall,
        audio: Option<&[u8]>,
        format: AudioFormat,
        backlog: bool,
    ) -> Attempt {
        #[cfg(test)]
        assert_ne!(call.talkgroup, tests::PANIC_TALKGROUP, "injected");
        let (content_type, body) = crate::multipart::build_multipart_with_priority(
            call,
            &self.cfg.api_key,
            self.cfg.system_id,
            audio,
            format,
            if backlog {
                "backlog"
            } else {
                &self.cfg.priority
            },
        );
        match self
            .agent
            .post(&self.cfg.url)
            .header("Content-Type", &content_type)
            .send(&body[..])
        {
            Ok(mut resp) => {
                let status = resp.status().as_u16();
                let retry_after = resp
                    .headers()
                    .get("Retry-After")
                    .and_then(|v| v.to_str().ok())
                    .and_then(|v| v.trim().parse::<u64>().ok());
                let body = resp.body_mut().read_to_string().unwrap_or_default();
                classify_with_retry_after(status, &body, retry_after)
            }
            Err(e) => Attempt::Retry(e.to_string()),
        }
    }

    fn spool_call(
        &mut self,
        call: &FinishedCall,
        audio: Option<&[u8]>,
        format: AudioFormat,
        reason: &str,
    ) {
        match self.spool.store(call, audio, format.extension()) {
            Ok(bytes) => {
                self.metrics.spooled.inc();
                tracing::warn!(
                    call = %call.audio_stem(),
                    bytes,
                    reason = %reason,
                    "call spooled for retry"
                );
            }
            Err(e) => {
                self.metrics.failed.inc();
                tracing::error!(call = %call.audio_stem(), error = %e, "could not spool call");
            }
        }
        let sweep = self.spool.enforce_after_store();
        self.report_sweep(sweep);
    }

    /// Keep a live call Keyup refused, out of the drain's way.
    fn quarantine_live(&mut self, call: &FinishedCall, audio: Option<&[u8]>, format: AudioFormat) {
        let ext = format.extension();
        match self.spool.store_quarantined(call, audio, ext) {
            Ok(_) => self.metrics.quarantined.inc(),
            Err(e) => {
                tracing::error!(call = %call.audio_stem(), error = %e, "could not quarantine a refused call; it is lost")
            }
        }
        let sweep = self.spool.enforce_after_store();
        self.report_sweep(sweep);
    }

    /// Decide whether old calls go up as `backlog` (the rule) or as live (the
    /// way out when Keyup will not take them as backlog).
    ///
    /// Keyup may refuse backlog for as long as it likes: paused by its
    /// operator, its backlog queue full, its transcription too far behind. The
    /// spool is then the only copy, and its cap deletes the oldest calls. So
    /// once Keyup is refusing, old calls go up as live while they fill over
    /// half the cap (until they are under a quarter), or once it has refused
    /// for [`BACKLOG_REFUSED_LIMIT`] without an outage in between (until none
    /// is left). A spool that is
    /// merely full, with Keyup taking the backlog, changes nothing: sending it
    /// as live would be no faster and would crowd out the live calls.
    fn choose_backlog_class(&mut self, spooled_bytes: u64) {
        let refused_for = self.backlog_refused_since.map(|at| at.elapsed());
        let cap = self.cfg.spool_cap_bytes;
        let full = if self.backlog_as_live {
            cap / 4
        } else {
            cap / 2
        };
        let as_live =
            refused_for.is_some_and(|d| d >= self.backlog_refusal_limit || spooled_bytes > full);
        if as_live && !self.backlog_as_live {
            tracing::warn!(
                refused_for_s = refused_for.unwrap_or_default().as_secs(),
                spooled_bytes,
                cap_bytes = cap,
                "Keyup keeps refusing backlog calls; sending old spooled calls as live before the spool has to drop them"
            );
        } else if !as_live && self.backlog_as_live {
            tracing::info!("old spooled calls go up as backlog again");
        }
        self.backlog_as_live = as_live;
    }

    /// Whether a spooled call is old enough to go up as `backlog`. A recorder
    /// configured for any class but `live` already chose; that stands.
    ///
    /// A start time Keyup would call out of range came from a broken clock and
    /// says nothing about the call's age. Keyup files such a call under its
    /// arrival time when it is live and refuses it as backlog, so it is not
    /// old. One stamped in the future never is.
    fn is_old(&self, entry: &SpoolEntry, now_ms: i64) -> bool {
        self.cfg.priority == "live"
            && entry
                .started_at_ms()
                .is_some_and(|at| at >= MIN_CALL_MS && now_ms - at > BACKLOG_AFTER_MS)
    }

    /// Retry spooled calls: the recent ones, then the backlog, each oldest
    /// first.
    ///
    /// A pass that has got nothing through stops at the first failure — the
    /// server is still down, and walking the whole spool into a dead endpoint
    /// helps nobody; if that failure was a transport error or a 5xx the
    /// circuit opens. Once Keyup is taking calls, a failing entry no longer
    /// stops the pass: it is skipped (and retried after every other entry on
    /// later passes) until [`QUARANTINE_AFTER`] failures move it aside. Live
    /// calls arriving mid-drain are handled first: a fresh call must never
    /// wait behind a backlog.
    fn drain(&mut self, rx: &BoundedReceiver<FinishedCall>) {
        // Nothing to drain into while uploads are held; the backlog waits for
        // the release, which is exactly what the hold is for.
        if self.cfg.hold.is_held() || self.in_auth_backoff() {
            self.backlog_refused_since = None;
            return;
        }
        let mut entries = self.spool.entries();
        let present: HashSet<&Path> = entries.iter().map(|e| e.json.as_path()).collect();
        self.failures.retain(|p, _| present.contains(p.as_path()));
        let now_ms = trunkd_core::Timestamp::now().unix_millis();
        if !entries.iter().any(|e| self.is_old(e, now_ms)) {
            self.backlog_refused_since = None;
        }
        let spooled_bytes = entries.iter().map(|e| e.bytes).sum();
        self.choose_backlog_class(spooled_bytes);
        if entries.is_empty() {
            // Nothing to probe with: let the next live call be the probe.
            self.close_circuit();
            self.accepted_at_last_pass = self.accepted;
            return;
        }
        // Stable, so each group stays oldest-first: entries that have not
        // failed yet, then the ones that have. Within each, calls still recent
        // enough for a page or an export go before the backlog.
        entries.sort_by_key(|e| (self.failures.contains_key(&e.json), self.is_old(e, now_ms)));
        tracing::debug!(pending = entries.len(), "draining spool");

        let accepted_before = self.accepted_at_last_pass;
        let mut failed: Vec<(SpoolEntry, String)> = Vec::new();
        let mut consecutive = 0u32;
        for entry in entries {
            self.in_hand = None;
            // Live calls take priority over the backlog.
            loop {
                match rx.try_recv() {
                    Ok(call) => self.handle(call),
                    Err(crossbeam_channel::TryRecvError::Empty) => break,
                    Err(crossbeam_channel::TryRecvError::Disconnected) => {
                        self.disconnected = true;
                        break;
                    }
                }
            }
            // Shutting down: every accepted call is handled, and the rest is
            // on disk. A long backlog would outlast systemd's patience.
            if self.disconnected {
                break;
            }

            let now_ms = trunkd_core::Timestamp::now().unix_millis();
            let backlog = self.is_old(&entry, now_ms) && !self.backlog_as_live;
            if backlog && in_future(self.backlog_throttle_until) {
                continue;
            }
            self.in_hand = Some(entry.clone());
            // A file that will not read is left for the next pass, never
            // posted around: Keyup would refuse the call for the missing part.
            let Some(text) = read_spooled(&entry.json) else {
                continue;
            };
            let Some(call) = std::str::from_utf8(&text).ok().and_then(call_from_sidecar) else {
                self.quarantine(&entry, "its sidecar is not readable JSON");
                continue;
            };
            let mut format = self.cfg.audio_format;
            let audio = match &entry.audio {
                None => None,
                Some(path) => {
                    let Some(bytes) = read_spooled(path) else {
                        continue;
                    };
                    if bytes.is_empty() {
                        self.quarantine(&entry, "its audio file is empty");
                        continue;
                    }
                    format = spooled_format(path, format).unwrap_or(format);
                    Some(bytes)
                }
            };

            let (msg, keyup_down) =
                match self.deliver(&call, audio.as_deref(), format, false, backlog) {
                    Attempt::Uploaded | Attempt::Duplicate => {
                        if backlog {
                            self.backlog_refused_since = None;
                        }
                        self.spool.remove(&entry);
                        self.failures.remove(&entry.json);
                        consecutive = 0;
                        continue;
                    }
                    Attempt::Permanent(msg) => {
                        self.quarantine(&entry, &msg);
                        consecutive = 0;
                        continue;
                    }
                    Attempt::Throttled(_) if backlog && !in_future(self.throttle_until) => {
                        self.backlog_refused_since.get_or_insert_with(Instant::now);
                        self.choose_backlog_class(spooled_bytes);
                        continue;
                    }
                    Attempt::Auth(_) | Attempt::Throttled(_) | Attempt::Held => break,
                    Attempt::Retry(msg) => (msg, true),
                    Attempt::Rejected(msg) => (msg, false),
                };
            consecutive += 1;
            let taking_calls = self.accepted > accepted_before;
            if !taking_calls && keyup_down {
                self.open_circuit(&msg);
            }
            failed.push((entry, msg));
            if !taking_calls || consecutive >= DRAIN_MAX_CONSECUTIVE_FAILURES {
                break;
            }
        }

        self.in_hand = None;

        // Counted only when Keyup took some other call since the last pass:
        // then the refusal is about this call, not about Keyup being down.
        let taking_calls = self.accepted > accepted_before;
        for (entry, msg) in failed {
            self.note_failure(entry, &msg, taking_calls);
        }
        self.accepted_at_last_pass = self.accepted;
        self.spool.prune_empty_dirs();
    }

    /// Record one failed drain attempt for `entry`, and quarantine it once it
    /// has failed [`QUARANTINE_AFTER`] times with the same answer while Keyup
    /// was taking other calls.
    fn note_failure(&mut self, entry: SpoolEntry, msg: &str, counts: bool) {
        let signature = answer_signature(msg);
        let rec = self
            .failures
            .entry(entry.json.clone())
            .or_insert_with(|| EntryFailures {
                signature: signature.to_owned(),
                count: 0,
            });
        if rec.signature != signature {
            rec.signature = signature.to_owned();
            rec.count = 0;
        }
        if counts {
            rec.count += 1;
        }
        if rec.count < QUARANTINE_AFTER {
            return;
        }
        let reason = format!("failed {} times while Keyup takes others: {msg}", rec.count);
        self.quarantine(&entry, &reason);
    }

    /// Move a spooled call aside; it is counted, logged, and never deleted
    /// here (the cap and the floor evict quarantined calls first).
    fn quarantine(&mut self, entry: &SpoolEntry, reason: &str) {
        self.failures.remove(&entry.json);
        match self.spool.quarantine(entry) {
            Ok(dest) => {
                self.metrics.quarantined.inc();
                tracing::warn!(
                    call = %entry.json.display(),
                    reason,
                    to = %dest.display(),
                    "spooled call quarantined"
                );
            }
            Err(e) => tracing::error!(
                call = %entry.json.display(),
                reason,
                error = %e,
                "could not quarantine a spooled call; it stays in the spool"
            ),
        }
    }

    fn in_auth_backoff(&mut self) -> bool {
        match self.auth_backoff_until {
            Some(until) if Instant::now() < until => true,
            Some(_) => {
                self.auth_backoff_until = None;
                self.auth_logged = false;
                false
            }
            None => false,
        }
    }

    fn begin_auth_backoff(&mut self, msg: &str) {
        if !self.auth_logged {
            tracing::error!(
                url = %self.cfg.url,
                reason = %msg,
                backoff_s = self.cfg.auth_backoff.as_secs(),
                "Keyup rejected the API key; calls are being spooled"
            );
            self.auth_logged = true;
        }
        self.auth_backoff_until = Some(Instant::now() + self.cfg.auth_backoff);
        self.backlog_refused_since = None;
    }

    /// Enforce both storage limits and publish what they saw.
    ///
    /// Walks the whole spool, so it runs at startup and on the drain timer; a
    /// store uses [`Spool::enforce_after_store`], which does not.
    fn sweep_spool(&mut self) {
        self.metrics.quarantined.add(self.spool.quarantine_strays());
        let sweep = self.spool.enforce_limits();
        self.report_sweep(sweep);
    }

    fn report_sweep(&mut self, sweep: Sweep) {
        self.floor_alarm
            .check(&sweep, self.spool.dir(), self.cfg.spool_min_free_bytes);
        self.metrics
            .floor_unreachable
            .set(u64::from(sweep.floor_unreachable));
        if sweep.cap_evicted > 0 {
            self.metrics.spool_evicted.add(sweep.cap_evicted);
            tracing::warn!(
                evicted = sweep.cap_evicted,
                cap_bytes = self.cfg.spool_cap_bytes,
                "spool over cap; dropped the oldest calls"
            );
        }
        if sweep.floor_evicted > 0 {
            self.metrics.spool_evicted.add(sweep.floor_evicted);
            tracing::warn!(
                evicted = sweep.floor_evicted,
                free_bytes = sweep.free_bytes.unwrap_or(0),
                min_free_bytes = self.cfg.spool_min_free_bytes,
                "volume below its free-space floor; dropped the oldest calls"
            );
        }
        self.metrics.spool_bytes.set(sweep.bytes);
        // 0 is "not measured": the gauge would otherwise claim a full disk on a
        // platform that cannot answer the question.
        self.metrics
            .disk_free_bytes
            .set(sweep.free_bytes.unwrap_or(0));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::Arc;

    use trunkd_call::CallBuilder;
    use trunkd_core::Metrics;

    use crate::hold::{HoldSource, UplinkHold};
    use crate::{KeyupUplink, Spool, UplinkConfig};

    /// How a [`CountingServer`] answers: given the request's index (0-based)
    /// and its text (headers and multipart body, lossily decoded), a status
    /// and a body.
    type Responder = Box<dyn Fn(u64, &str) -> (u16, String) + Send>;

    /// A one-thread HTTP server that counts the call-upload requests it saw and
    /// answers every one of them with Keyup's success body (or whatever its
    /// [`Responder`] says).
    ///
    /// The point of the counter is the negative assertion: a held uplink must
    /// not merely *fail* to upload, it must never open the socket at all.
    struct CountingServer {
        url: String,
        seen: Arc<AtomicU64>,
        stop: Arc<std::sync::atomic::AtomicBool>,
    }

    impl CountingServer {
        fn start() -> CountingServer {
            Self::start_with(Box::new(|_, _| (200, "Call imported successfully.".into())))
        }

        fn start_with(respond: Responder) -> CountingServer {
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
            let port = listener.local_addr().expect("addr").port();
            listener
                .set_nonblocking(true)
                .expect("the accept loop polls so it can be stopped");
            let seen = Arc::new(AtomicU64::new(0));
            let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let (s, st) = (seen.clone(), stop.clone());
            std::thread::spawn(move || {
                while !st.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((mut sock, _)) => {
                            let n = s.fetch_add(1, Ordering::Relaxed);
                            let _ = sock.set_nonblocking(false);
                            let request = read_request(&mut sock).unwrap_or_default();
                            let (status, body) = respond(n, &String::from_utf8_lossy(&request));
                            let _ = sock.write_all(
                                format!(
                                    "HTTP/1.1 {status} X\r\n{}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                                    if (300..400).contains(&status) {
                                        "Location: /login\r\n"
                                    } else {
                                        ""
                                    },
                                    body.len()
                                )
                                .as_bytes(),
                            );
                            let _ = sock.flush();
                        }
                        Err(_) => std::thread::sleep(Duration::from_millis(5)),
                    }
                }
            });
            CountingServer {
                url: format!("http://127.0.0.1:{port}/api/call-upload"),
                seen,
                stop,
            }
        }

        fn seen(&self) -> u64 {
            self.seen.load(Ordering::Relaxed)
        }
    }

    impl Drop for CountingServer {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
        }
    }

    /// Consume one request, headers and declared body, so the client never sees
    /// a reply land before its upload finished. Returns all of it.
    fn read_request(sock: &mut std::net::TcpStream) -> std::io::Result<Vec<u8>> {
        let mut buf = Vec::new();
        let mut byte = [0u8; 1];
        while !buf.ends_with(b"\r\n\r\n") {
            if sock.read(&mut byte)? == 0 {
                return Ok(buf);
            }
            buf.push(byte[0]);
        }
        let head = String::from_utf8_lossy(&buf).to_ascii_lowercase();
        let len = head
            .lines()
            .find_map(|l| l.strip_prefix("content-length:"))
            .and_then(|v| v.trim().parse::<usize>().ok())
            .unwrap_or(0);
        let mut body = vec![0u8; len];
        sock.read_exact(&mut body)?;
        buf.extend_from_slice(&body);
        Ok(buf)
    }

    struct TempDir(std::path::PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let mut p = std::env::temp_dir();
            p.push(format!(
                "trunkd-hold-{tag}-{}-{:?}",
                std::process::id(),
                std::thread::current().id()
            ));
            let _ = std::fs::remove_dir_all(&p);
            std::fs::create_dir_all(&p).expect("temp dir");
            TempDir(p)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn sample_call() -> FinishedCall {
        let at = 1_788_012_000_123i64;
        let mut b = CallBuilder::new("Example Network", "Site 1", at, 852_137_500, 52101);
        b.talker(9_000_011, at, true, None);
        b.push_pcm(&[7i16; 8000]);
        b.finish(at + 1000)
    }

    /// Poll until `f` holds or the deadline passes; returns whether it held.
    fn wait_for(mut f: impl FnMut() -> bool) -> bool {
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            if f() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        f()
    }

    #[test]
    fn a_held_uplink_spools_without_opening_a_socket_and_drains_on_release() {
        let server = CountingServer::start();
        let dir = TempDir::new("spools");
        let metrics = Metrics::new();
        let hold = Arc::new(UplinkHold::new(true));
        let uplink = KeyupUplink::start(
            UplinkConfig {
                url: server.url.clone(),
                spool_dir: dir.0.clone(),
                // Fast enough that the release is observed inside the test,
                // slow enough that the held pass is not a race.
                drain_interval: Duration::from_millis(100),
                audio_format: trunkd_call::AudioFormat::Wav,
                hold: hold.clone(),
                ..UplinkConfig::default()
            },
            &metrics,
        )
        .expect("uplink starts");

        uplink.submit(sample_call());
        let spool = Spool::open(dir.0.clone(), 1 << 30).expect("open");
        assert!(
            wait_for(|| spool.entries().len() == 1),
            "a held call is written to the spool"
        );
        // Give the drain timer several passes to prove it stays away.
        std::thread::sleep(Duration::from_millis(400));
        assert_eq!(server.seen(), 0, "and no request is attempted while held");
        assert_eq!(uplink.stats().uploaded, 0);

        hold.set(false, HoldSource::Panel);
        assert!(
            wait_for(|| spool.entries().is_empty()),
            "releasing the hold drains the spool"
        );
        assert!(server.seen() >= 1, "which means the socket is opened again");
        uplink.shutdown();
        assert_eq!(metrics.counter("uplink.uploaded").get(), 1);
    }

    #[test]
    fn a_drain_uploads_the_calls_and_leaves_the_event_spool_alone() {
        // The radio-event spool is `<spool>/events`; its batches are JSON
        // objects too. A drain once posted each one as a talkgroup-0 call,
        // Keyup refused it, and the batch was deleted as a permanent failure.
        let server = CountingServer::start();
        let dir = TempDir::new("drain-events");
        let events =
            crate::events::EventSpool::open(dir.0.join("events"), 1 << 30).expect("event spool");
        let body = r#"{"site":{"system":"S"},"events":[{"kind":"affiliation"}]}"#;
        events.store(body, 1_788_012_000_500, 0).expect("batch");
        events.store(body, 1_788_012_001_500, 1).expect("batch");
        let batches: Vec<_> = events.entries().into_iter().map(|e| e.path).collect();
        assert_eq!(batches.len(), 2);

        let metrics = Metrics::new();
        let hold = Arc::new(UplinkHold::new(true));
        let uplink = KeyupUplink::start(
            UplinkConfig {
                url: server.url.clone(),
                spool_dir: dir.0.clone(),
                drain_interval: Duration::from_millis(100),
                audio_format: trunkd_call::AudioFormat::Wav,
                hold: hold.clone(),
                ..UplinkConfig::default()
            },
            &metrics,
        )
        .expect("uplink starts");
        uplink.submit(sample_call());
        let spool = Spool::open(dir.0.clone(), 1 << 30).expect("open");
        assert!(wait_for(|| spool.entries().len() == 1), "the call spools");

        hold.set(false, HoldSource::Panel);
        assert!(wait_for(|| spool.entries().is_empty()), "the call drains");
        // Several more drain passes: none of them may reach the event spool.
        std::thread::sleep(Duration::from_millis(400));
        uplink.shutdown();
        assert_eq!(server.seen(), 1, "exactly one upload: the call");
        assert_eq!(metrics.counter("uplink.uploaded").get(), 1);
        assert!(
            batches.iter().all(|p| p.is_file()),
            "every event batch is still on disk"
        );
        assert_eq!(events.entries().len(), 2);
    }

    /// The variant, without the message: what the table test compares.
    fn kind(a: &Attempt) -> &'static str {
        match a {
            Attempt::Uploaded => "uploaded",
            Attempt::Duplicate => "duplicate",
            Attempt::Permanent(_) => "permanent",
            Attempt::Auth(_) => "auth",
            Attempt::Retry(_) => "retry",
            Attempt::Rejected(_) => "rejected",
            Attempt::Throttled(_) => "throttled",
            Attempt::Held => "held",
        }
    }

    #[test]
    fn only_keyups_documented_answers_settle_a_call() {
        // (status, body, verdict). `uploaded` and `duplicate` delete the
        // spooled copy, `permanent` quarantines it; the rest leave it there.
        let table: &[(u16, &str, &str)] = &[
            (200, "Call imported successfully.", "uploaded"),
            (200, "ok", "uploaded"),
            (201, "", "uploaded"),
            (200, "duplicate call rejected", "duplicate"),
            // Documented as final: the call as posted can never be accepted.
            (200, "incomplete call data: no talkgroup", "permanent"),
            (400, "incomplete call data: no audio", "permanent"),
            (400, "incomplete call data: no system", "permanent"),
            (
                400,
                "incomplete call data: a unit call has no talkgroup",
                "permanent",
            ),
            (
                400,
                r#"{"error": "no_call_time", "class": "backlog"}"#,
                "permanent",
            ),
            // Keyup's words behind a status Keyup does not use for them.
            (404, "incomplete call data: no audio", "rejected"),
            (422, "incomplete call data: no audio", "rejected"),
            // Misconfiguration: spool and back off.
            (401, "invalid key", "auth"),
            (401, "", "auth"),
            (200, "invalid key", "auth"),
            (403, "CSRF check failed", "auth"),
            // Flow control.
            (429, "queue full, retry later", "throttled"),
            (507, "insufficient storage", "throttled"),
            // Keyup down, hung or overloaded.
            (408, "", "retry"),
            (500, "import failed: OperationalError", "retry"),
            (502, "Bad Gateway", "retry"),
            (503, "down for maintenance", "retry"),
            (504, "", "retry"),
            // Undocumented: kept and retried, never deleted.
            (400, "Bad Request", "rejected"),
            (400, r#"{"error": "bad_priority"}"#, "rejected"),
            (404, "<html>Not Found</html>", "rejected"),
            (405, "Method Not Allowed", "rejected"),
            (409, "", "rejected"),
            (413, "audio file too large", "rejected"),
            (413, "<html>Request Entity Too Large</html>", "rejected"),
            (422, "Unprocessable Entity", "rejected"),
            (302, "", "rejected"),
        ];
        for &(status, body, want) in table {
            assert_eq!(
                kind(&classify(status, body)),
                want,
                "HTTP {status} {body:?}"
            );
        }
    }

    #[test]
    fn a_throttle_honours_retry_after_within_bounds() {
        assert_eq!(
            classify_with_retry_after(429, r#"{"error":"queue_full"}"#, Some(45)),
            Attempt::Throttled(Duration::from_secs(45))
        );
        assert_eq!(
            classify_with_retry_after(429, "", None),
            Attempt::Throttled(THROTTLE_DEFAULT)
        );
        assert_eq!(
            classify_with_retry_after(507, "", Some(100_000)),
            Attempt::Throttled(THROTTLE_MAX)
        );
        assert_eq!(
            classify_with_retry_after(429, "", Some(1)),
            Attempt::Throttled(THROTTLE_MIN)
        );
    }

    #[test]
    fn the_same_answer_means_the_same_status() {
        assert_eq!(answer_signature("HTTP 422: nope"), "422");
        assert_eq!(answer_signature("HTTP 422: something else"), "422");
        assert_eq!(answer_signature("timeout: global"), "transport");
        assert_eq!(answer_signature("connection refused"), "transport");
    }

    /// An uplink against `server` with a fast drain and WAV audio (no MP3
    /// encoder in the loop), not held.
    fn uplink_for(server: &CountingServer, dir: &TempDir, metrics: &Metrics) -> KeyupUplink {
        KeyupUplink::start(
            UplinkConfig {
                url: server.url.clone(),
                spool_dir: dir.0.clone(),
                drain_interval: Duration::from_millis(100),
                timeout: Duration::from_secs(5),
                audio_format: trunkd_call::AudioFormat::Wav,
                ..UplinkConfig::default()
            },
            metrics,
        )
        .expect("uplink starts")
    }

    fn call_at(at: i64, talkgroup: u32) -> FinishedCall {
        let mut b = CallBuilder::new("Example Network", "Site 1", at, 852_137_500, talkgroup);
        b.talker(9_000_011, at, false, None);
        b.push_pcm(&[7i16; 8000]);
        b.finish(at + 1000)
    }

    #[test]
    fn a_call_the_full_queue_cannot_take_is_spooled_not_dropped() {
        // Keyup hangs on the first upload; the worker is stuck in it.
        let server = CountingServer::start_with(Box::new(|n, _| {
            if n == 0 {
                std::thread::sleep(Duration::from_millis(1500));
            }
            (200, "Call imported successfully.".into())
        }));
        let dir = TempDir::new("overflow");
        let metrics = Metrics::new();
        let uplink = KeyupUplink::start(
            UplinkConfig {
                url: server.url.clone(),
                spool_dir: dir.0.clone(),
                queue_capacity: 1,
                drain_interval: Duration::from_millis(100),
                audio_format: trunkd_call::AudioFormat::Wav,
                ..UplinkConfig::default()
            },
            &metrics,
        )
        .expect("uplink starts");

        let at = 1_788_012_000_123i64;
        assert_eq!(uplink.submit(call_at(at, 52101)), crate::Submitted::Queued);
        assert!(wait_for(|| server.seen() == 1), "the worker is in the POST");
        assert_eq!(
            uplink.submit(call_at(at + 10_000, 52101)),
            crate::Submitted::Queued
        );
        // The queue (one deep) is full: this one goes to disk, right here.
        let overflow = call_at(at + 20_000, 52101);
        let stem = overflow.audio_stem();
        assert_eq!(uplink.submit(overflow), crate::Submitted::Spooled);
        let spool = Spool::open(dir.0.clone(), 1 << 30).expect("open");
        let on_disk = spool.entries();
        assert_eq!(on_disk.len(), 1);
        assert!(on_disk[0].json.to_string_lossy().contains(&stem));
        assert!(on_disk[0].audio.is_some(), "with its audio");
        let stats = uplink.stats();
        assert_eq!(stats.spooled_on_pressure, 1);
        assert_eq!(stats.queue_dropped, 0, "nothing was lost");

        // And once Keyup answers, all three arrive.
        assert!(wait_for(|| metrics.counter("uplink.uploaded").get() == 3));
        assert!(wait_for(|| spool.entries().is_empty()));
        uplink.shutdown();
    }

    #[test]
    fn a_503_then_200_uploads_the_call_exactly_once() {
        let server = CountingServer::start_with(Box::new(|n, _| {
            if n == 0 {
                (503, "down for maintenance".into())
            } else {
                (200, "Call imported successfully.".into())
            }
        }));
        let dir = TempDir::new("503-200");
        let metrics = Metrics::new();
        let uplink = uplink_for(&server, &dir, &metrics);
        uplink.submit(call_at(1_788_012_000_123, 52101));
        let spool = Spool::open(dir.0.clone(), 1 << 30).expect("open");
        assert!(wait_for(|| metrics.counter("uplink.uploaded").get() == 1));
        assert!(
            wait_for(|| spool.entries().is_empty()),
            "the drain removed it"
        );
        // More drain passes: nothing is sent twice.
        std::thread::sleep(Duration::from_millis(400));
        let stats = uplink.stats();
        uplink.shutdown();
        assert_eq!(server.seen(), 2, "the refused POST and the drained one");
        assert_eq!(stats.uploaded, 1);
        assert_eq!(stats.duplicates, 0);
        assert_eq!(stats.spooled, 1);
        assert!(
            !stats.circuit_open,
            "the drain's success closed the circuit"
        );
    }

    /// One passing 503 must not hold live calls in the spool until the next
    /// regular drain.
    #[test]
    fn a_passing_failure_is_probed_before_the_next_drain() {
        let server = CountingServer::start_with(Box::new(|n, _| {
            if n == 0 {
                (503, "restarting".into())
            } else {
                (200, "Call imported successfully.".into())
            }
        }));
        let dir = TempDir::new("early-probe");
        let metrics = Metrics::new();
        let uplink = KeyupUplink::start(
            UplinkConfig {
                url: server.url.clone(),
                spool_dir: dir.0.clone(),
                drain_interval: Duration::from_secs(600),
                audio_format: trunkd_call::AudioFormat::Wav,
                ..UplinkConfig::default()
            },
            &metrics,
        )
        .expect("uplink starts");
        uplink.submit(call_at(OLD, 52101));
        assert!(wait_for(|| metrics.counter("uplink.uploaded").get() == 1));
        assert!(!uplink.stats().circuit_open);
        uplink.shutdown();
    }

    /// A long backlog must not hold up a shutdown: systemd kills a recorder
    /// that takes too long, and the spool is safe on disk.
    #[test]
    fn a_shutdown_leaves_the_backlog_for_the_next_run() {
        let server = CountingServer::start_with(Box::new(|_, _| {
            std::thread::sleep(Duration::from_millis(100));
            (200, "Call imported successfully.".into())
        }));
        let dir = TempDir::new("shutdown-drain");
        let spool = Spool::open(dir.0.clone(), 1 << 30).expect("open");
        for i in 0..40 {
            spool
                .store(&call_at(OLD + i * 10_000, 1), Some(b"audio"), "wav")
                .expect("store");
        }
        let metrics = Metrics::new();
        let uplink = uplink_for(&server, &dir, &metrics);
        assert!(wait_for(|| server.seen() >= 2));
        uplink.submit(call_at(OLD - 10_000, 2));
        let live_was_pending = Instant::now();
        uplink.shutdown();
        assert!(live_was_pending.elapsed() < Duration::from_secs(2));
        let left = spool.entries().len();
        assert!(left > 20, "{left} of 40 left for the next run");
        assert!(server.seen() < 20);
    }

    #[test]
    fn while_keyup_is_failing_live_calls_go_straight_to_the_spool() {
        let server = CountingServer::start_with(Box::new(|_, _| (503, "down".into())));
        let dir = TempDir::new("circuit");
        let metrics = Metrics::new();
        let uplink = KeyupUplink::start(
            UplinkConfig {
                url: server.url.clone(),
                spool_dir: dir.0.clone(),
                // No drain inside the test: only live calls reach the server.
                drain_interval: Duration::from_secs(600),
                audio_format: trunkd_call::AudioFormat::Wav,
                ..UplinkConfig::default()
            },
            &metrics,
        )
        .expect("uplink starts");
        let at = 1_788_012_000_123i64;
        uplink.submit(call_at(at, 52101));
        assert!(wait_for(|| uplink.stats().spooled == 1));
        assert!(uplink.stats().circuit_open);
        for i in 1..4 {
            uplink.submit(call_at(at + i * 10_000, 52101));
        }
        assert!(wait_for(|| uplink.stats().spooled == 4));
        let stats = uplink.stats();
        uplink.shutdown();
        assert_eq!(server.seen(), 1, "only the first call waited on Keyup");
        assert_eq!(stats.spooled_on_pressure, 3);
    }

    #[test]
    fn a_404_from_a_proxy_keeps_the_call() {
        let server =
            CountingServer::start_with(Box::new(|_, _| (404, "<html>Not Found</html>".into())));
        let dir = TempDir::new("404");
        let metrics = Metrics::new();
        let uplink = uplink_for(&server, &dir, &metrics);
        uplink.submit(call_at(1_788_012_000_123, 52101));
        let spool = Spool::open(dir.0.clone(), 1 << 30).expect("open");
        assert!(
            wait_for(|| spool.entries().len() == 1),
            "spooled, not deleted"
        );
        // Many drain passes into the same 404.
        assert!(wait_for(|| server.seen() >= 5));
        let stats = uplink.stats();
        uplink.shutdown();
        assert_eq!(spool.entries().len(), 1, "still there");
        assert_eq!(stats.failed, 0);
        assert_eq!(
            stats.quarantined, 0,
            "Keyup took nothing else, so the call is not the problem"
        );
        assert!(spool.quarantined().is_empty());
    }

    #[test]
    fn a_redirect_to_a_login_page_keeps_the_call() {
        // A login proxy in front of Keyup: every POST is sent to its login
        // page, which answers 200. That page has not stored anything.
        for status in [301, 302, 303, 307, 308] {
            let server = CountingServer::start_with(Box::new(move |_, req| {
                if req.starts_with("GET /login ") {
                    (200, "<html>Sign in</html>".into())
                } else {
                    (status, String::new())
                }
            }));
            let dir = TempDir::new(&format!("redirect-{status}"));
            let metrics = Metrics::new();
            let uplink = uplink_for(&server, &dir, &metrics);
            uplink.submit(call_at(1_788_012_000_123, 52101));
            // The live attempt and a few drain passes.
            assert!(wait_for(|| server.seen() >= 4));
            let stats = uplink.stats();
            uplink.shutdown();
            let spool = Spool::open(dir.0.clone(), 1 << 30).expect("open");
            assert_eq!(spool.entries().len(), 1, "{status}: the call is kept");
            assert_eq!(stats.uploaded, 0, "{status}");
            assert_eq!(stats.quarantined, 0, "{status}: it is not the call's fault");
        }
    }

    #[test]
    fn a_poisoned_entry_is_quarantined_and_the_next_one_drains() {
        // Keyup refuses one talkgroup with an answer nobody documented, and
        // takes everything else.
        let server = CountingServer::start_with(Box::new(|_, req| {
            if req.contains("name=\"talkgroup\"\r\n\r\n666\r\n") {
                (422, "Unprocessable Entity".into())
            } else {
                (200, "Call imported successfully.".into())
            }
        }));
        let dir = TempDir::new("poison");
        let spool = Spool::open(dir.0.clone(), 1 << 30).expect("open");
        // Oldest first: the poisoned call is at the head of the drain.
        let wav = vec![1u8; 64];
        let poisoned = call_at(1_788_012_000_123, 666);
        spool.store(&poisoned, Some(&wav), "wav").expect("store");
        spool
            .store(&call_at(1_788_098_400_123, 52101), Some(&wav), "wav")
            .expect("store");
        assert_eq!(spool.entries().len(), 2);

        let metrics = Metrics::new();
        let uplink = uplink_for(&server, &dir, &metrics);
        assert!(
            wait_for(|| metrics.counter("uplink.uploaded").get() >= 1),
            "the entry behind the poisoned one drains"
        );
        // Live traffic keeps going through, which is the evidence that the
        // refusals are about that one call.
        let mut at = 1_788_200_000_000i64;
        let quarantined = wait_for(|| {
            at += 10_000;
            uplink.submit(call_at(at, 52101));
            std::thread::sleep(Duration::from_millis(60));
            uplink.stats().quarantined == 1
        });
        assert!(quarantined, "quarantined after {QUARANTINE_AFTER} refusals");
        let stats = uplink.stats();
        uplink.shutdown();

        assert!(spool.entries().is_empty(), "the drain is clear");
        let q = spool.quarantined();
        assert_eq!(q.len(), 1, "moved, not deleted");
        assert!(q[0].json.starts_with(dir.0.join(crate::QUARANTINE_DIR)));
        assert!(q[0].json.to_string_lossy().contains(&poisoned.audio_stem()));
        assert!(q[0].audio.is_some(), "with its audio");
        assert_eq!(stats.failed, 0, "a refusal is not a deletion");
    }

    #[test]
    fn a_duplicate_answer_still_empties_the_spool() {
        let server = CountingServer::start_with(Box::new(|n, _| {
            if n == 0 {
                (503, "down".into())
            } else {
                (200, "duplicate call rejected".into())
            }
        }));
        let dir = TempDir::new("dup");
        let metrics = Metrics::new();
        let uplink = uplink_for(&server, &dir, &metrics);
        uplink.submit(call_at(1_788_012_000_123, 52101));
        assert!(wait_for(|| metrics.counter("uplink.duplicates").get() == 1));
        let spool = Spool::open(dir.0.clone(), 1 << 30).expect("open");
        assert!(wait_for(|| spool.entries().is_empty()));
        let stats = uplink.stats();
        uplink.shutdown();
        assert_eq!(stats.uploaded, 0);
        assert!(spool.quarantined().is_empty());
    }

    /// A server that keeps every request's text and answers with `respond`.
    fn recording_server(
        respond: Responder,
    ) -> (CountingServer, Arc<std::sync::Mutex<Vec<String>>>) {
        let log = Arc::new(std::sync::Mutex::new(Vec::new()));
        let l = log.clone();
        let server = CountingServer::start_with(Box::new(move |n, req| {
            l.lock().unwrap().push(req.to_owned());
            respond(n, req)
        }));
        (server, log)
    }

    fn accept_all() -> Responder {
        Box::new(|_, _| (200, "Call imported successfully.".into()))
    }

    /// One multipart field, as it appears on the wire.
    fn has_field(req: &str, name: &str, value: &str) -> bool {
        req.contains(&format!("name=\"{name}\"\r\n\r\n{value}\r\n"))
    }

    /// Posting a call on this talkgroup panics, live or drained.
    pub(super) const PANIC_TALKGROUP: u32 = 65_000;
    /// A call of this talkgroup panics [`Overflow::store`]'s encoder.
    pub(super) const PANIC_ENCODER_TALKGROUP: u32 = 65_001;

    const OLD: i64 = 1_788_012_000_123;

    #[test]
    fn a_spooled_call_keyup_refuses_is_quarantined_with_its_audio() {
        let server = CountingServer::start_with(Box::new(|_, _| {
            (400, "incomplete call data: dateTime out of range".into())
        }));
        let dir = TempDir::new("refused-drain");
        let spool = Spool::open(dir.0.clone(), 1 << 30).expect("open");
        spool
            .store(&call_at(OLD, 52101), Some(&[1u8; 64]), "wav")
            .expect("store");
        let metrics = Metrics::new();
        let uplink = uplink_for(&server, &dir, &metrics);
        assert!(wait_for(|| spool.entries().is_empty()));
        assert!(wait_for(|| uplink.stats().quarantined == 1));
        uplink.shutdown();
        let q = spool.quarantined();
        assert_eq!(q.len(), 1, "moved, not deleted");
        assert!(q[0].audio.is_some(), "with its audio");
        assert_eq!(server.seen(), 1, "and not retried");
    }

    #[test]
    fn a_live_call_keyup_refuses_is_quarantined_with_its_audio() {
        let server = CountingServer::start_with(Box::new(|_, _| {
            (400, "incomplete call data: dateTime out of range".into())
        }));
        let dir = TempDir::new("refused-live");
        let spool = Spool::open(dir.0.clone(), 1 << 30).expect("open");
        let metrics = Metrics::new();
        let uplink = uplink_for(&server, &dir, &metrics);
        uplink.submit(call_at(OLD, 52101));
        assert!(wait_for(|| uplink.stats().quarantined == 1));
        uplink.shutdown();
        assert!(spool.entries().is_empty(), "nothing for the drain to retry");
        let q = spool.quarantined();
        assert_eq!(q.len(), 1);
        assert!(q[0].audio.is_some(), "with its audio");
        assert_eq!(server.seen(), 1);
    }

    /// A clear call posted without audio is one Keyup always refuses, so an
    /// encoder failure must not cost the call its audio.
    #[test]
    fn a_live_call_the_encoder_fails_on_goes_up_as_wav() {
        let (server, log) = recording_server(accept_all());
        let dir = TempDir::new("encoder-live");
        let metrics = Metrics::new();
        let mp3 = AudioFormat::default();
        let (tx, thread) = worker_thread(&server, &dir, &metrics, |_| Ok(u64::MAX), mp3);
        tx.send(call_at(OLD, PANIC_ENCODER_TALKGROUP));
        assert!(wait_for(|| metrics.counter("uplink.uploaded").get() == 1));
        drop(tx);
        thread.join().expect("ends cleanly");
        assert_eq!(metrics.counter("uplink.worker_panics").get(), 0);
        assert_eq!(metrics.counter("uplink.failed").get(), 0);
        let log = log.lock().expect("log");
        assert!(log[0].contains("audio/wav"), "sent as WAV with its audio");
    }

    #[test]
    fn a_spooled_call_with_empty_audio_is_quarantined_without_a_request() {
        let server = CountingServer::start();
        let dir = TempDir::new("empty-audio");
        let spool = Spool::open(dir.0.clone(), 1 << 30).expect("open");
        spool
            .store(&call_at(OLD, 52101), Some(&[1u8; 64]), "wav")
            .expect("store");
        let audio = spool.entries()[0].audio.clone().expect("audio");
        std::fs::write(&audio, b"").expect("truncate");
        let metrics = Metrics::new();
        let uplink = uplink_for(&server, &dir, &metrics);
        assert!(wait_for(|| spool.entries().is_empty()));
        uplink.shutdown();
        assert_eq!(server.seen(), 0, "never posted without its audio");
        assert_eq!(spool.quarantined().len(), 1);
        assert_eq!(metrics.counter("uplink.spool_quarantined").get(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn a_spooled_call_whose_audio_cannot_be_read_waits_for_it() {
        use std::os::unix::fs::PermissionsExt;
        let (server, log) = recording_server(accept_all());
        let dir = TempDir::new("unreadable-audio");
        let spool = Spool::open(dir.0.clone(), 1 << 30).expect("open");
        spool
            .store(&call_at(OLD, 52101), Some(&[1u8; 64]), "wav")
            .expect("store");
        let audio = spool.entries()[0].audio.clone().expect("audio");
        let mode = |m| std::fs::set_permissions(&audio, std::fs::Permissions::from_mode(m));
        mode(0o000).expect("chmod");
        if std::fs::read(&audio).is_ok() {
            return; // root reads everything: nothing to test
        }
        let metrics = Metrics::new();
        let uplink = uplink_for(&server, &dir, &metrics);
        std::thread::sleep(Duration::from_millis(500));
        assert_eq!(server.seen(), 0, "never posted without its audio");
        assert_eq!(spool.entries().len(), 1, "and still in the spool");
        mode(0o600).expect("chmod");
        assert!(wait_for(|| spool.entries().is_empty()), "then it drains");
        uplink.shutdown();
        assert!(log.lock().unwrap()[0].contains("name=\"audio\""));
    }

    #[test]
    fn spooled_audio_is_labelled_by_its_own_format() {
        let (server, log) = recording_server(accept_all());
        let dir = TempDir::new("format-change");
        let spool = Spool::open(dir.0.clone(), 1 << 30).expect("open");
        // Spooled as MP3; the recorder now runs with WAV (`uplink_for`).
        spool
            .store(&call_at(OLD, 52101), Some(&[1u8; 64]), "mp3")
            .expect("store");
        let metrics = Metrics::new();
        let uplink = uplink_for(&server, &dir, &metrics);
        assert!(wait_for(|| server.seen() == 1));
        uplink.shutdown();
        let req = log.lock().unwrap()[0].clone();
        assert!(has_field(&req, "audioType", "audio/mpeg"), "{req}");
        assert!(req.contains(&format!("{OLD}.mp3")));
        assert!(!req.contains("audio/wav"));
    }

    #[test]
    fn an_unparseable_sidecar_is_quarantined_with_its_audio() {
        let server = CountingServer::start();
        let dir = TempDir::new("bad-sidecar");
        let spool = Spool::open(dir.0.clone(), 1 << 30).expect("open");
        // Zero-length (power loss), truncated, and not even UTF-8.
        for (i, text) in [&b""[..], &b"{\"short_name\": \"Ex"[..], &b"\xff\xfe"[..]]
            .iter()
            .enumerate()
        {
            let call = call_at(OLD + i as i64 * 10_000, 52101);
            spool.store(&call, Some(&[1u8; 64]), "wav").expect("store");
            let json = dir.0.join(format!("2026/08/29/{}.json", call.audio_stem()));
            std::fs::write(json, text).expect("corrupt");
        }
        let metrics = Metrics::new();
        let uplink = uplink_for(&server, &dir, &metrics);
        assert!(wait_for(|| spool.entries().is_empty()));
        uplink.shutdown();
        assert_eq!(server.seen(), 0);
        let q = spool.quarantined();
        assert_eq!(q.len(), 3);
        assert!(q.iter().all(|e| e.audio.is_some()), "with their audio");
        assert_eq!(metrics.counter("uplink.spool_quarantined").get(), 3);
    }

    fn minutes_ago(n: i64) -> i64 {
        trunkd_core::Timestamp::now().unix_millis() - n * 60_000
    }

    #[test]
    fn only_old_spooled_calls_drain_as_backlog() {
        let (server, log) = recording_server(accept_all());
        let dir = TempDir::new("priority");
        let spool = Spool::open(dir.0.clone(), 1 << 30).expect("open");
        for (at, tg) in [(OLD, 1), (minutes_ago(61), 2), (minutes_ago(55), 3)] {
            spool
                .store(&call_at(at, tg), Some(&[1u8; 64]), "wav")
                .expect("store");
        }
        let metrics = Metrics::new();
        let uplink = uplink_for(&server, &dir, &metrics);
        // A live call is live whatever its own stamp says.
        uplink.submit(call_at(OLD, 4));
        assert!(wait_for(|| uplink.stats().uploaded == 4));
        uplink.shutdown();
        let log = log.lock().unwrap();
        for (tg, want) in [(1, "backlog"), (2, "backlog"), (3, "live"), (4, "live")] {
            let req = log
                .iter()
                .find(|r| has_field(r, "talkgroup", &tg.to_string()))
                .expect("uploaded");
            assert!(has_field(req, "priority", want), "talkgroup {tg}: {want}");
        }
        // Keyup only announces pages and exports for recent live-band calls,
        // so the recent one must not wait out the old ones.
        let order: Vec<_> = [3, 1]
            .iter()
            .map(|tg| {
                log.iter()
                    .position(|r| has_field(r, "talkgroup", &tg.to_string()))
            })
            .collect();
        assert!(order[0] < order[1], "the recent call drains first");
    }

    #[test]
    fn a_spooled_call_stamped_by_a_broken_clock_drains_as_live() {
        // Booted without NTP: 1970, the end of 1999, and two days ahead.
        // Then the first second Keyup believes.
        let y2k = 946_684_800_000;
        let stamps = [
            (3_600_000, "live"),
            (y2k - 1, "live"),
            (minutes_ago(-2 * 24 * 60), "live"),
            (y2k, "backlog"),
        ];
        let (server, log) = recording_server(accept_all());
        let dir = TempDir::new("broken-clock");
        let spool = Spool::open(dir.0.clone(), 1 << 30).expect("open");
        for (tg, (at, _)) in (1..).zip(stamps) {
            spool
                .store(&call_at(at, tg), Some(&[1u8; 64]), "wav")
                .expect("store");
        }
        let metrics = Metrics::new();
        let uplink = uplink_for(&server, &dir, &metrics);
        assert!(wait_for(|| uplink.stats().uploaded == 4));
        uplink.shutdown();
        let log = log.lock().unwrap();
        for (tg, (at, want)) in (1..).zip(stamps) {
            let tg: u32 = tg;
            let req = log
                .iter()
                .find(|r| has_field(r, "talkgroup", &tg.to_string()))
                .expect("uploaded");
            assert!(has_field(req, "priority", want), "started at {at}: {want}");
        }
    }

    #[test]
    fn a_backlog_429_pauses_the_backlog_and_nothing_else() {
        let (server, log) = recording_server(Box::new(|_, req| {
            if has_field(req, "priority", "backlog") {
                (429, r#"{"error":"queue_full","class":"backlog"}"#.into())
            } else {
                (200, "Call imported successfully.".into())
            }
        }));
        let dir = TempDir::new("backlog-429");
        let spool = Spool::open(dir.0.clone(), 1 << 30).expect("open");
        for i in 0..3 {
            spool
                .store(&call_at(OLD + i * 10_000, 1), Some(&[1u8; 64]), "wav")
                .expect("store");
        }
        let metrics = Metrics::new();
        let uplink = uplink_for(&server, &dir, &metrics);
        assert!(wait_for(|| server.seen() == 1), "one backlog probe");
        // Live goes direct, and a recent spooled call still drains.
        uplink.submit(call_at(minutes_ago(0), 2));
        assert!(wait_for(|| uplink.stats().uploaded == 1));
        assert_eq!(uplink.stats().spooled, 0, "the live call never spooled");
        spool
            .store(&call_at(minutes_ago(5), 3), Some(&[1u8; 64]), "wav")
            .expect("store");
        assert!(wait_for(|| uplink.stats().uploaded == 2));
        uplink.shutdown();
        assert_eq!(spool.entries().len(), 3, "the backlog waits in the spool");
        let backlog = log
            .lock()
            .unwrap()
            .iter()
            .filter(|r| has_field(r, "priority", "backlog"))
            .count();
        assert_eq!(backlog, 1, "and is not retried inside Retry-After");
    }

    #[test]
    fn a_live_429_pauses_the_backlog_too() {
        let server = CountingServer::start_with(Box::new(|_, _| (429, "queue full".into())));
        let dir = TempDir::new("live-429");
        let metrics = Metrics::new();
        let uplink = uplink_for(&server, &dir, &metrics);
        uplink.submit(call_at(OLD, 1));
        assert!(wait_for(|| uplink.stats().spooled == 1));
        std::thread::sleep(Duration::from_millis(400));
        uplink.shutdown();
        assert_eq!(server.seen(), 1, "no drain into a full live queue");
    }

    /// A worker over `dir` whose free-space reading is `free`, which is the
    /// way in for a panic: the worker takes one at every sweep.
    fn worker_thread(
        server: &CountingServer,
        dir: &TempDir,
        metrics: &Metrics,
        free: crate::FreeSpaceFn,
        format: AudioFormat,
    ) -> (
        trunkd_core::chan::BoundedSender<FinishedCall>,
        std::thread::JoinHandle<()>,
    ) {
        let cfg = UplinkConfig {
            url: server.url.clone(),
            drain_interval: Duration::from_millis(100),
            audio_format: format,
            ..UplinkConfig::default()
        };
        let spool = Spool::open(dir.0.clone(), 1 << 30)
            .expect("open")
            .with_free_space_source(free);
        let m = UplinkMetrics::new(metrics);
        let overflow = Overflow {
            spool: spool.clone(),
            format: cfg.audio_format,
            metrics: m.clone(),
        };
        let worker = Worker::new(cfg, spool, m);
        let (tx, rx) = trunkd_core::chan::bounded(8);
        let thread = std::thread::spawn(move || worker.run_restarting(rx, &overflow));
        (tx, thread)
    }

    #[test]
    fn a_panic_on_the_uplink_thread_does_not_stop_uploads() {
        static READS: AtomicU64 = AtomicU64::new(0);
        fn panics_once(_: &Path) -> std::io::Result<u64> {
            assert!(READS.fetch_add(1, Ordering::Relaxed) > 0, "first sweep");
            Ok(u64::MAX)
        }
        let server = CountingServer::start();
        let dir = TempDir::new("panic-once");
        let metrics = Metrics::new();
        let (tx, thread) = worker_thread(&server, &dir, &metrics, panics_once, AudioFormat::Wav);
        tx.send(call_at(OLD, 1));
        assert!(wait_for(|| metrics.counter("uplink.uploaded").get() == 1));
        assert_eq!(metrics.counter("uplink.worker_panics").get(), 1);
        drop(tx);
        thread.join().expect("ends cleanly");
    }

    #[test]
    fn an_uplink_thread_that_keeps_panicking_spools_its_queue_and_ends() {
        fn always_panics(_: &Path) -> std::io::Result<u64> {
            panic!("every sweep")
        }
        let server = CountingServer::start();
        let dir = TempDir::new("panic-always");
        let metrics = Metrics::new();
        let (tx, thread) = worker_thread(&server, &dir, &metrics, always_panics, AudioFormat::Wav);
        tx.send(call_at(OLD, 1));
        tx.send(call_at(OLD + 10_000, 1));
        thread.join().expect("the thread ends, it does not unwind");
        assert_eq!(
            tx.send(call_at(OLD + 20_000, 1)),
            trunkd_core::chan::SendOutcome::Disconnected,
            "which is what the recorder acts on"
        );
        let spool = Spool::open(dir.0.clone(), 1 << 30).expect("open");
        assert_eq!(spool.entries().len(), 2, "the queued calls are on disk");
    }

    #[test]
    fn an_encoder_that_panics_costs_no_queued_call() {
        fn always_panics(_: &Path) -> std::io::Result<u64> {
            panic!("every sweep")
        }
        let server = CountingServer::start();
        let dir = TempDir::new("panic-encoder");
        let metrics = Metrics::new();
        let mp3 = AudioFormat::default();
        let (tx, thread) = worker_thread(&server, &dir, &metrics, always_panics, mp3);
        tx.send(call_at(OLD, PANIC_ENCODER_TALKGROUP));
        tx.send(call_at(OLD + 10_000, 1));
        thread.join().expect("the thread ends, it does not unwind");
        let spool = Spool::open(dir.0.clone(), 1 << 30).expect("open");
        let mut kept: Vec<(bool, bool)> = Vec::new();
        for e in spool.entries() {
            let audio = e.audio.expect("with its audio");
            let wav = audio.extension().is_some_and(|x| x == "wav");
            let hers = audio
                .to_string_lossy()
                .contains(&format!("_{PANIC_ENCODER_TALKGROUP}_"));
            assert!(std::fs::metadata(&audio).expect("audio").len() > 0);
            kept.push((hers, wav));
        }
        kept.sort_unstable();
        assert_eq!(
            kept,
            [(false, false), (true, true)],
            "WAV only where MP3 failed"
        );
    }

    #[test]
    fn a_spooled_call_that_panics_the_drain_is_quarantined_and_the_rest_drain() {
        let server = CountingServer::start();
        let dir = TempDir::new("panic-drain");
        let spool = Spool::open(dir.0.clone(), 1 << 30).expect("open");
        for (i, tg) in [PANIC_TALKGROUP, 1].into_iter().enumerate() {
            spool
                .store(
                    &call_at(OLD + i as i64 * 10_000, tg),
                    Some(&[1u8; 64]),
                    "wav",
                )
                .expect("store");
        }
        let metrics = Metrics::new();
        let (tx, thread) =
            worker_thread(&server, &dir, &metrics, |_| Ok(u64::MAX), AudioFormat::Wav);
        assert!(wait_for(|| spool.entries().is_empty()));
        drop(tx);
        thread.join().expect("ends cleanly");
        assert_eq!(metrics.counter("uplink.uploaded").get(), 1);
        assert_eq!(metrics.counter("uplink.worker_panics").get(), 1);
        let q = spool.quarantined();
        assert_eq!(q.len(), 1);
        assert!(q[0].audio.is_some());
    }

    #[test]
    fn a_live_call_that_panics_the_worker_survives_without_a_loop() {
        let server = CountingServer::start();
        let dir = TempDir::new("panic-live");
        let spool = Spool::open(dir.0.clone(), 1 << 30).expect("open");
        let metrics = Metrics::new();
        let (tx, thread) =
            worker_thread(&server, &dir, &metrics, |_| Ok(u64::MAX), AudioFormat::Wav);
        tx.send(call_at(OLD, PANIC_TALKGROUP));
        tx.send(call_at(OLD + 10_000, 1));
        // Spooled by the first panic; the drain's one retry panics again,
        // which is where it stops.
        assert!(wait_for(|| spool.quarantined().len() == 1));
        assert!(wait_for(|| metrics.counter("uplink.uploaded").get() == 1));
        std::thread::sleep(Duration::from_millis(400));
        assert!(!thread.is_finished());
        drop(tx);
        thread.join().expect("ends cleanly");
        assert_eq!(metrics.counter("uplink.worker_panics").get(), 2);
        let audio = spool.quarantined()[0].audio.clone().expect("its audio");
        assert_eq!(std::fs::read(audio).unwrap().len(), 44 + 2 * 8000);
        assert!(spool.entries().is_empty());
    }

    #[test]
    fn a_panic_after_a_live_call_is_on_disk_does_not_store_it_twice() {
        // The sweep that follows the store is what panics here.
        static READS: AtomicU64 = AtomicU64::new(0);
        fn second_read_panics(_: &Path) -> std::io::Result<u64> {
            assert!(READS.fetch_add(1, Ordering::Relaxed) != 1, "second sweep");
            Ok(u64::MAX)
        }
        let server =
            CountingServer::start_with(Box::new(|_, _| (400, "incomplete call data: x".into())));
        let dir = TempDir::new("panic-after");
        let spool = Spool::open(dir.0.clone(), 1 << 30).expect("open");
        let metrics = Metrics::new();
        let (tx, thread) = worker_thread(
            &server,
            &dir,
            &metrics,
            second_read_panics,
            AudioFormat::Wav,
        );
        tx.send(call_at(OLD, 1));
        assert!(wait_for(
            || metrics.counter("uplink.worker_panics").get() == 1
        ));
        drop(tx);
        thread.join().expect("ends cleanly");
        assert_eq!(spool.quarantined().len(), 1);
        assert!(
            spool.entries().is_empty(),
            "already kept, so not spooled again"
        );
        assert_eq!(server.seen(), 1);
    }

    /// A worker to drain by hand over three old calls, with a spool cap of
    /// `cap_per_spooled` times what they occupy, and a queue to pass it.
    fn old_calls_worker(
        server: &CountingServer,
        dir: &TempDir,
        cap_per_spooled: f64,
    ) -> (
        Worker,
        BoundedReceiver<FinishedCall>,
        trunkd_core::chan::BoundedSender<FinishedCall>,
    ) {
        let spool = Spool::open(dir.0.clone(), 1 << 30).expect("open");
        for i in 0..3 {
            spool
                .store(&call_at(OLD + i * 10_000, 1), Some(&[1u8; 64]), "wav")
                .expect("store");
        }
        let cfg = UplinkConfig {
            url: server.url.clone(),
            spool_cap_bytes: (spool.total_bytes() as f64 * cap_per_spooled) as u64,
            audio_format: AudioFormat::Wav,
            ..UplinkConfig::default()
        };
        let worker = Worker::new(cfg, spool, UplinkMetrics::new(&Metrics::new()));
        // The sender is held by the test: without one the worker is stopping.
        let (tx, rx) = trunkd_core::chan::bounded(1);
        (worker, rx, tx)
    }

    fn refuse_backlog() -> Responder {
        Box::new(|_, req| {
            if has_field(req, "priority", "backlog") {
                (429, "queue full".into())
            } else {
                (200, "Call imported successfully.".into())
            }
        })
    }

    fn priorities(log: &std::sync::Mutex<Vec<String>>) -> Vec<&'static str> {
        log.lock()
            .unwrap()
            .iter()
            .map(|r| {
                if has_field(r, "priority", "backlog") {
                    "backlog"
                } else {
                    "live"
                }
            })
            .collect()
    }

    #[test]
    fn the_backlog_drains_again_once_its_pause_expires() {
        let (server, log) = recording_server(Box::new(|n, _| {
            if n == 0 {
                (429, "queue full".into())
            } else {
                (200, "Call imported successfully.".into())
            }
        }));
        let dir = TempDir::new("backlog-resumes");
        let (mut worker, rx, _tx) = old_calls_worker(&server, &dir, 100.0);
        worker.drain(&rx);
        assert!(in_future(worker.backlog_throttle_until));
        worker.drain(&rx);
        assert_eq!(server.seen(), 1, "paused");
        // Retry-After is at least 5 s; shorten what is left of it.
        worker.backlog_throttle_until = Some(Instant::now() + Duration::from_millis(50));
        std::thread::sleep(Duration::from_millis(80));
        worker.drain(&rx);
        assert!(worker.spool.entries().is_empty());
        assert_eq!(priorities(&log), ["backlog"; 4]);
    }

    #[test]
    fn a_refused_backlog_goes_up_live_when_the_spool_is_half_full() {
        let (server, log) = recording_server(refuse_backlog());
        let dir = TempDir::new("backlog-half-full");
        let (mut worker, rx, _tx) = old_calls_worker(&server, &dir, 1.5);
        worker.drain(&rx);
        assert_eq!(priorities(&log), ["backlog", "live", "live"]);
        // Under a quarter of the cap again, the last one can wait its turn.
        worker.drain(&rx);
        assert_eq!(server.seen(), 3);
        assert_eq!(worker.spool.entries().len(), 1);
    }

    #[test]
    fn a_backlog_refused_for_hours_goes_up_live() {
        let (server, log) = recording_server(refuse_backlog());
        let dir = TempDir::new("backlog-hours");
        let (mut worker, rx, _tx) = old_calls_worker(&server, &dir, 100.0);
        worker.backlog_refusal_limit = Duration::from_millis(50);
        worker.drain(&rx);
        worker.drain(&rx);
        assert_eq!(priorities(&log), ["backlog"], "not yet");
        std::thread::sleep(Duration::from_millis(80));
        worker.drain(&rx);
        assert!(worker.spool.entries().is_empty());
        assert_eq!(priorities(&log), ["backlog", "live", "live", "live"]);
        // With the backlog gone, the next old call starts over as backlog.
        worker.drain(&rx);
        assert!(!worker.backlog_as_live && worker.backlog_refused_since.is_none());
    }

    #[test]
    fn an_outage_does_not_count_as_keyup_refusing_the_backlog() {
        // One refusal, then hours in which Keyup never got to refuse again.
        type Outage = fn(&mut Worker, &BoundedReceiver<FinishedCall>);
        let outages: [(&str, u16, Outage); 3] = [
            ("down", 503, |w, rx| w.drain(rx)),
            ("bad key", 401, |w, rx| {
                w.drain(rx);
                w.auth_backoff_until = None;
            }),
            ("held", 200, |w, rx| {
                w.cfg.hold.set(true, HoldSource::Panel);
                w.drain(rx);
                w.cfg.hold.set(false, HoldSource::Panel);
            }),
        ];
        for (what, status, outage) in outages {
            let (server, log) = recording_server(Box::new(move |n, _| match n {
                0 => (429, "queue full".into()),
                1 if status != 200 => (status, String::new()),
                _ => (200, "Call imported successfully.".into()),
            }));
            let dir = TempDir::new(&format!("backlog-outage-{status}"));
            let (mut worker, rx, _tx) = old_calls_worker(&server, &dir, 100.0);
            worker.backlog_refusal_limit = Duration::from_millis(50);
            worker.drain(&rx);
            assert_eq!(server.seen(), 1, "{what}");
            worker.backlog_throttle_until = None;
            outage(&mut worker, &rx);
            std::thread::sleep(Duration::from_millis(80));
            worker.drain(&rx);
            assert!(worker.spool.entries().is_empty(), "{what}");
            let sent = priorities(&log);
            assert!(sent.iter().all(|p| *p == "backlog"), "{what}: {sent:?}");
        }
    }

    #[test]
    fn a_full_spool_stays_backlog_while_keyup_takes_it() {
        let (server, log) = recording_server(accept_all());
        let dir = TempDir::new("backlog-taken");
        let (mut worker, rx, _tx) = old_calls_worker(&server, &dir, 1.5);
        worker.drain(&rx);
        assert!(worker.spool.entries().is_empty());
        assert_eq!(priorities(&log), ["backlog"; 3]);
    }
}
