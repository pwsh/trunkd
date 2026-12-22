// SPDX-License-Identifier: GPL-3.0-or-later
//! The bounded offline spool.
//!
//! When Keyup cannot be reached the call is written to disk instead of being
//! lost (ARCHITECTURE §3, `trunkd-uplink`):
//!
//! ```text
//! <spool_dir>/YYYY/MM/DD/<system>_<talkgroup>_<start-unix-ms>.mp3   the audio
//! <spool_dir>/YYYY/MM/DD/<system>_<talkgroup>_<start-unix-ms>.json  the sidecar
//! ```
//!
//! The date directory is the call's **start** date in UTC. Both files are
//! written to a `.tmp` sibling, synced, and renamed into place (and the
//! directory synced after), so a crash or power loss mid-write never leaves a
//! half call behind — the spool is the only state in the process that matters,
//! and it is crash-safe by construction (ARCHITECTURE §6). The audio is
//! written first and the sidecar last, so a file-ingest watcher that sees the
//! JSON always finds complete audio beside it.
//!
//! Two sites that share a system label can hear one grant in the same
//! millisecond, which gives both calls the same name. The second is stored as
//! `<system>_<talkgroup>~2_<start-unix-ms>`, and so on: a store never replaces
//! another call. `~` appears in no other part of a name.
//!
//! An encrypted call spools its sidecar alone: Keyup ingests a metadata-only
//! call from the JSON.
//!
//! The sidecar is [`trunkd_call::sidecar_json`], which means a spool directory
//! can be handed to Keyup's file ingest as-is *and* can be read back by
//! [`call_from_sidecar`] when the uplink retries.
//!
//! The directory is bounded twice over — a byte cap on what trunkd keeps and a
//! free-space floor on what the volume must keep free for everyone else — both
//! evicting oldest-first from [`Spool::enforce_limits`]. See the
//! [`disk`](crate::disk) module for the reasoning.
//!
//! # Quarantine
//!
//! ```text
//! <spool_dir>/quarantine/YYYY/MM/DD/<stem>.{mp3,json}
//! ```
//!
//! A call Keyup refuses for good, a spooled call that keeps failing while
//! Keyup accepts everything around it, and one whose files are damaged (an
//! unparseable sidecar, empty audio) are moved here rather than deleted, so
//! they stop holding up the drain without being lost. Nothing retries it: an
//! operator looks at it, and either moves it back under the spool root or
//! deletes it. It still counts against the cap and the floor — it is evicted
//! *first*, being the least likely to ever be delivered — so a quarantine that
//! grows cannot fill the disk either.

use std::collections::HashSet;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime};

use serde_json::Value;
use time::OffsetDateTime;
use trunkd_call::{
    sidecar_json, BroadcastifyOutcome, CallKind, FinishedCall, FrequencySegment, SourceQuality,
    SourceSegment,
};
use trunkd_core::{Metric, Metrics};

use crate::disk::{self, FreeSpaceFn, Sweep};

/// The quarantine directory's name under the spool root. Not all digits, so
/// [`is_owned_dir`] keeps every walk of the spool proper out of it.
pub const QUARANTINE_DIR: &str = "quarantine";

/// How old a stray file must be before [`Spool::quarantine_strays`] moves it.
///
/// A store writes `.tmp` files, and for a moment has the audio in place without
/// its sidecar. That takes milliseconds, seconds on a bad disk; an hour also
/// leaves room for an operator copying files back by hand.
pub const STRAY_AGE: Duration = Duration::from_secs(60 * 60);

/// How many calls of one name a directory holds before a store fails.
///
/// Each is another site under the same system label, hearing the same
/// talkgroup start in the same millisecond.
const MAX_NAMESAKES: u32 = 100;

/// One spooled call: its sidecar, the audio beside it (absent when encrypted),
/// and what the pair costs on disk.
#[derive(Clone, Debug)]
pub struct SpoolEntry {
    /// Path of the JSON sidecar.
    pub json: PathBuf,
    /// Path of the audio file, if this call has audio.
    pub audio: Option<PathBuf>,
    /// Total bytes of both files.
    pub bytes: u64,
    /// Modification time of the sidecar, used for oldest-first ordering.
    pub written_at: SystemTime,
}

impl SpoolEntry {
    /// When the call started, from the file name ([`Spool::store`] ends it with
    /// the unix milliseconds), so a drain can sort and skip without reading.
    pub fn started_at_ms(&self) -> Option<i64> {
        self.json
            .file_stem()?
            .to_str()?
            .rsplit('_')
            .next()?
            .parse()
            .ok()
    }
}

/// A directory of spooled calls with a size cap and a free-space floor.
///
/// The two limits are independent and both evict oldest-first: the cap bounds
/// what trunkd itself keeps on the volume, the floor keeps the volume usable no
/// matter who else is filling it. See the [`disk`](crate::disk) module for why
/// both exist.
#[derive(Clone, Debug)]
pub struct Spool {
    dir: PathBuf,
    cap_bytes: u64,
    min_free_bytes: u64,
    free_space: FreeSpaceFn,
    /// Bytes on disk as of the last [`Spool::enforce_limits`] walk, plus and
    /// minus what was stored and removed since. Shared by every clone.
    usage: Arc<AtomicU64>,
    /// Names (without extension) being written right now, so that two threads
    /// never choose the same one. Shared by every clone.
    writing: Arc<Mutex<HashSet<PathBuf>>>,
    /// Files renamed into place without a successful sync.
    sync_failures: Metric,
    sync_file: fn(&fs::File) -> io::Result<()>,
}

impl Spool {
    /// Open (creating if needed) a spool rooted at `dir`, capped at
    /// `cap_bytes` total.
    ///
    /// The free-space floor is off until [`Spool::with_min_free_bytes`] sets
    /// one: a spool opened by a test or a tool has no business deleting calls
    /// because the host's disk happens to be full.
    pub fn open(dir: impl Into<PathBuf>, cap_bytes: u64) -> io::Result<Self> {
        let dir = dir.into();
        fs::create_dir_all(&dir)?;
        Ok(Spool {
            dir,
            cap_bytes,
            min_free_bytes: 0,
            free_space: disk::available_space,
            usage: Arc::default(),
            writing: Arc::default(),
            sync_failures: Metrics::new().counter("sync_failures"),
            sync_file: fs::File::sync_all,
        })
    }

    /// Also evict whenever the volume has less than `bytes` free. 0 disables
    /// the floor.
    pub fn with_min_free_bytes(mut self, bytes: u64) -> Self {
        self.min_free_bytes = bytes;
        self
    }

    /// Count failed file syncs in `metric` (a private one until then).
    pub fn with_sync_failures(mut self, metric: Metric) -> Self {
        self.sync_failures = metric;
        self
    }

    /// Replace the free-space source. For tests: enforcement must be
    /// exercisable without depending on the host's disk.
    pub fn with_free_space_source(mut self, free_space: FreeSpaceFn) -> Self {
        self.free_space = free_space;
        self
    }

    /// The spool root.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Write one call: `<YYYY>/<MM>/<DD>/<stem>.<ext>` plus `<stem>.json`.
    ///
    /// The stem is [`FinishedCall::audio_stem`], numbered when another call
    /// already has it (see the module docs).
    ///
    /// Returns the bytes written. Pass `audio: None` for a metadata-only call.
    /// Blocks on the disk (both files are synced): never call it from a DSP
    /// thread.
    pub fn store(&self, call: &FinishedCall, audio: Option<&[u8]>, ext: &str) -> io::Result<u64> {
        self.store_under(&self.dir, call, audio, ext)
    }

    /// [`Spool::store`] straight into quarantine, for a call Keyup refused
    /// before it was ever spooled.
    pub fn store_quarantined(
        &self,
        call: &FinishedCall,
        audio: Option<&[u8]>,
        ext: &str,
    ) -> io::Result<u64> {
        self.store_under(&self.dir.join(QUARANTINE_DIR), call, audio, ext)
    }

    /// Whether `call` is already on disk, spooled or quarantined.
    pub fn holds(&self, call: &FinishedCall) -> bool {
        let date = date_path(call.started_at_ms);
        let stem = call.audio_stem();
        let sidecar = sidecar_json(call);
        [
            self.dir.join(&date),
            self.dir.join(QUARANTINE_DIR).join(date),
        ]
        .iter()
        .any(|dir| (1..=MAX_NAMESAKES).any(|n| is_sidecar(dir, &numbered(&stem, n), &sidecar)))
    }

    /// Choose the name a call is written under in `dir`: `stem`, or the first
    /// numbered form of it that belongs to no other call. A name whose sidecar
    /// already reads `sidecar` is this very call, and is used again.
    fn claim_name(&self, dir: &Path, stem: &str, sidecar: Option<&str>) -> io::Result<NameClaim> {
        let mut writing = lock_names(&self.writing);
        for name in (1..=MAX_NAMESAKES).map(|n| numbered(stem, n)) {
            let path = dir.join(&name);
            if writing.contains(&path) {
                continue;
            }
            if !in_use(dir, &name) || sidecar.is_some_and(|s| is_sidecar(dir, &name, s)) {
                writing.insert(path.clone());
                return Ok(NameClaim {
                    writing: self.writing.clone(),
                    path,
                    name,
                });
            }
        }
        Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!("{MAX_NAMESAKES} calls are already named {stem}"),
        ))
    }

    fn store_under(
        &self,
        base: &Path,
        call: &FinishedCall,
        audio: Option<&[u8]>,
        ext: &str,
    ) -> io::Result<u64> {
        let dir = base.join(date_path(call.started_at_ms));
        let sidecar = sidecar_json(call);
        let claim = self.claim_name(&dir, &call.audio_stem(), Some(&sidecar))?;
        let stem = &claim.name;

        let mut written = 0u64;
        if let Some(bytes) = audio.filter(|b| !b.is_empty()) {
            let path = dir.join(format!("{stem}.{ext}"));
            self.write_atomic(&path, bytes)?;
            written += bytes.len() as u64;
        }
        self.write_atomic(&dir.join(format!("{stem}.json")), sidecar.as_bytes())?;
        written += sidecar.len() as u64;
        self.usage.fetch_add(written, Ordering::Relaxed);
        Ok(written)
    }

    /// Write `bytes` to `path` via a temporary sibling and a rename.
    ///
    /// The data is synced before the rename and the directory after it. Without
    /// the first, a power loss can leave the final name on a zero-length file;
    /// without the second, no file at all.
    fn write_atomic(&self, path: &Path, bytes: &[u8]) -> io::Result<()> {
        let tmp = path.with_extension(format!(
            "{}.tmp",
            path.extension().and_then(|e| e.to_str()).unwrap_or("part")
        ));
        let written = create_file_in_new_dir(&tmp).and_then(|mut f| {
            f.write_all(bytes)?;
            // The bytes are written; only their durability is in doubt. A file
            // that might not survive a power cut beats no file.
            if let Err(e) = (self.sync_file)(&f) {
                self.sync_failures.inc();
                tracing::warn!(path = %path.display(), error = %e, "could not sync a spooled file; keeping it unsynced");
            }
            trace_step("sync", &tmp);
            Ok(())
        });
        match written.and_then(|()| fs::rename(&tmp, path)) {
            Ok(()) => {
                trace_step("rename", path);
                if let Some(dir) = path.parent() {
                    sync_dir(dir);
                }
                Ok(())
            }
            Err(e) => {
                let _ = fs::remove_file(&tmp);
                Err(e)
            }
        }
    }

    /// Every spooled call, oldest first.
    ///
    /// Ordering is by sidecar mtime (then path, so the order is total and
    /// stable): the spool is drained and evicted oldest-first.
    pub fn entries(&self) -> Vec<SpoolEntry> {
        oldest_first(&self.dir)
    }

    /// Every quarantined call, oldest first. See [`Spool::quarantine`].
    pub fn quarantined(&self) -> Vec<SpoolEntry> {
        oldest_first(&self.dir.join(QUARANTINE_DIR))
    }

    /// Move one entry out of the drain's way into
    /// `<spool>/quarantine/YYYY/MM/DD/`, keeping its files and their names
    /// (numbered, when another quarantined call has the name).
    ///
    /// The sidecar moves first: from that instant the drain no longer sees the
    /// entry, and a crash before the audio follows leaves the audio behind in
    /// the spool rather than a sidecar-only call the drain would post without
    /// its audio. Returns the sidecar's new path.
    pub fn quarantine(&self, entry: &SpoolEntry) -> io::Result<PathBuf> {
        let rel = entry.json.strip_prefix(&self.dir).map_err(|_| {
            io::Error::new(io::ErrorKind::InvalidInput, "entry is not in this spool")
        })?;
        let file = rel.file_name().and_then(|n| n.to_str()).unwrap_or_default();
        let dir = self
            .dir
            .join(QUARANTINE_DIR)
            .join(rel.parent().unwrap_or(Path::new("")));
        fs::create_dir_all(&dir)?;
        let (stem, ext) = split_name(file);
        // Audio left behind by a crash in here rejoins its sidecar by name.
        let plain = dir.join(file);
        if ext != ".json" && !plain.exists() && find_audio(&plain).0.is_none() {
            fs::rename(&entry.json, &plain)?;
            return Ok(plain);
        }
        let claim = self.claim_name(&dir, stem, None)?;
        let dest = dir.join(format!("{}{ext}", claim.name));
        fs::rename(&entry.json, &dest)?;
        if let Some(audio) = &entry.audio {
            if let Some(ext) = audio.extension().and_then(|e| e.to_str()) {
                let target = dir.join(format!("{}.{ext}", claim.name));
                if let Err(e) = fs::rename(audio, &target) {
                    tracing::warn!(
                        audio = %audio.display(),
                        error = %e,
                        "quarantined a call's sidecar but not its audio"
                    );
                }
            }
        }
        Ok(dest)
    }

    /// Move files that belong to no call into quarantine, and return how many.
    ///
    /// A crash leaves them: audio whose sidecar was never written (or was
    /// already deleted), and `.tmp` files. The drain cannot see either, and
    /// nothing else would ever count or evict them. Only files older than
    /// [`STRAY_AGE`] are touched, so a store in progress is safe.
    pub fn quarantine_strays(&self) -> u64 {
        let mut strays = Vec::new();
        collect_strays(&self.dir, &mut strays);
        let mut moved = 0;
        for stray in strays {
            let path = &stray.json;
            let old = stray.written_at.elapsed().is_ok_and(|age| age >= STRAY_AGE);
            // Looked at again: its sidecar may have arrived since the walk.
            if !old || !is_stray(path) {
                continue;
            }
            match self.quarantine(&stray) {
                Ok(dest) => {
                    moved += 1;
                    tracing::warn!(file = %path.display(), to = %dest.display(), "quarantined a file left behind by an interrupted write");
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => {
                    tracing::error!(file = %path.display(), error = %e, "could not quarantine a stray spool file");
                }
            }
        }
        moved
    }

    /// Total bytes currently spooled.
    pub fn total_bytes(&self) -> u64 {
        self.entries().iter().map(|e| e.bytes).sum()
    }

    /// Delete one entry (both files). Missing files are not an error — a drain
    /// that raced an eviction is normal.
    ///
    /// The sidecar goes first. Killed in between, that leaves audio alone,
    /// which [`Spool::quarantine_strays`] collects; the other way round leaves
    /// a sidecar the drain would post as a call without its audio.
    pub fn remove(&self, entry: &SpoolEntry) {
        match fs::remove_file(&entry.json) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => {
                tracing::error!(path = %entry.json.display(), error = %e, "could not delete a spooled call");
                return;
            }
            _ => {}
        }
        if let Some(audio) = &entry.audio {
            let _ = fs::remove_file(audio);
        }
        let _ = self
            .usage
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |u| {
                Some(u.saturating_sub(entry.bytes))
            });
    }

    /// Drop oldest entries until the spool fits under its cap *and* the volume
    /// is back above its free-space floor.
    ///
    /// Safe to call on a timer with nothing new stored — that is the point: a
    /// disk filled by something other than trunkd would otherwise only be
    /// noticed the next time a call happened to be spooled.
    ///
    /// What is quarantined counts towards both limits and goes first (stray
    /// files, then calls): it is the least likely ever to be delivered.
    pub fn enforce_limits(&self) -> Sweep {
        let mut entries = Vec::new();
        collect_strays(&self.dir.join(QUARANTINE_DIR), &mut entries);
        entries.extend(self.quarantined());
        entries.extend(self.entries());
        let sweep = disk::enforce(
            &entries,
            |e| e.bytes,
            |e| self.remove(e),
            &self.dir,
            self.cap_bytes,
            self.min_free_bytes,
            self.free_space,
        );
        self.usage.store(sweep.bytes, Ordering::Relaxed);
        sweep
    }

    /// [`Spool::enforce_limits`] for right after a store: answers from the
    /// running byte total, and walks the spool only when there is something
    /// to evict.
    ///
    /// A limit may be overrun by 1/64 before this acts; the walk that follows
    /// trims back to the limit itself, as the timer's does. Without that slack
    /// a spool sitting at its cap would be walked for every single call.
    ///
    /// Needs one [`Spool::enforce_limits`] first, to learn what is on disk.
    pub fn enforce_after_store(&self) -> Sweep {
        let bytes = self.usage.load(Ordering::Relaxed);
        let free_bytes = disk::measure(&self.dir, self.free_space);
        let floor_unreachable =
            free_bytes.is_some_and(|f| f.saturating_add(bytes) < self.min_free_bytes);
        let over_cap = bytes > self.cap_bytes.saturating_add(self.cap_bytes / 64);
        let under_floor =
            free_bytes.is_some_and(|f| f < self.min_free_bytes - self.min_free_bytes / 64);
        if over_cap || (under_floor && !floor_unreachable) {
            return self.enforce_limits();
        }
        Sweep {
            bytes,
            free_bytes,
            floor_unreachable,
            ..Sweep::default()
        }
    }

    /// Remove date directories left empty by draining or eviction.
    ///
    /// Best effort and cheap: `remove_dir` fails harmlessly on a non-empty
    /// directory, which is exactly the test we want.
    pub fn prune_empty_dirs(&self) {
        let _held = lock_date_dirs();
        prune(&self.dir, 0);
        // Its own `YYYY/MM/DD` under it; depth 0 keeps the quarantine root.
        prune(&self.dir.join(QUARANTINE_DIR), 0);
    }
}

/// A name [`Spool::claim_name`] chose, reserved until this is dropped.
struct NameClaim {
    writing: Arc<Mutex<HashSet<PathBuf>>>,
    path: PathBuf,
    name: String,
}

impl Drop for NameClaim {
    fn drop(&mut self) {
        lock_names(&self.writing).remove(&self.path);
    }
}

fn lock_names(names: &Mutex<HashSet<PathBuf>>) -> MutexGuard<'_, HashSet<PathBuf>> {
    names.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The `n`th call named `stem`. The number goes before the last field, which
/// stays the start time ([`SpoolEntry::started_at_ms`]).
fn numbered(stem: &str, n: u32) -> String {
    match stem.rsplit_once('_') {
        _ if n < 2 => stem.to_owned(),
        Some((head, at)) => format!("{head}~{n}_{at}"),
        None => format!("{stem}~{n}"),
    }
}

/// A spool file's name as its stem and the rest: `a.b_1.mp3.tmp` is `a.b_1`
/// and `.mp3.tmp` (a system label may contain dots).
fn split_name(file: &str) -> (&str, &str) {
    let whole = file.strip_suffix(".tmp").unwrap_or(file);
    let end = whole.rfind('.').unwrap_or(whole.len());
    file.split_at(end)
}

/// Whether any file of a call named `name` is in `dir`, finished or not.
fn in_use(dir: &Path, name: &str) -> bool {
    ["json"].iter().chain(&AUDIO_EXTENSIONS).any(|ext| {
        dir.join(format!("{name}.{ext}")).exists() || dir.join(format!("{name}.{ext}.tmp")).exists()
    })
}

/// Whether `name` in `dir` is the call whose sidecar is `sidecar`.
fn is_sidecar(dir: &Path, name: &str, sidecar: &str) -> bool {
    fs::read(dir.join(format!("{name}.json"))).is_ok_and(|text| text == sidecar.as_bytes())
}

/// `YYYY/MM/DD` for a unix-millisecond instant, in UTC.
fn date_path(unix_ms: i64) -> PathBuf {
    let secs = unix_ms.div_euclid(1000);
    let dt = OffsetDateTime::from_unix_timestamp(secs).unwrap_or(OffsetDateTime::UNIX_EPOCH);
    PathBuf::from(format!(
        "{:04}/{:02}/{:02}",
        dt.year(),
        u8::from(dt.month()),
        dt.day()
    ))
}

/// Held while a date directory is made and gets its first file, and while
/// empty ones are removed.
///
/// [`Spool::prune_empty_dirs`] runs on the uplink thread, and a call thread
/// that finds the queue full stores on its own: without this a new directory
/// can be pruned before its first file is in it, and the call is lost.
static DATE_DIRS: Mutex<()> = Mutex::new(());

fn lock_date_dirs() -> MutexGuard<'static, ()> {
    DATE_DIRS.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Create `path`, making its directory first, and sync the parents of any
/// directory that made, so a new day's directory survives a power loss along
/// with the call in it.
fn create_file_in_new_dir(path: &Path) -> io::Result<fs::File> {
    let dir = path.parent().unwrap_or(Path::new(""));
    let (file, missing) = {
        let _held = lock_date_dirs();
        let missing: Vec<&Path> = dir.ancestors().take_while(|d| !d.exists()).collect();
        fs::create_dir_all(dir)?;
        (fs::File::create(path)?, missing)
    };
    // The directory is not empty any more, so the syncs need no lock.
    for parent in missing.iter().filter_map(|d| d.parent()) {
        sync_dir(parent);
    }
    Ok(file)
}

/// Sync a directory's entries. Best effort: some filesystems refuse it, and
/// the call is written either way. Windows has no equivalent (a directory
/// cannot be opened as a file there).
fn sync_dir(dir: &Path) {
    #[cfg(unix)]
    if let Err(e) = fs::File::open(dir).and_then(|d| d.sync_all()) {
        tracing::debug!(dir = %dir.display(), error = %e, "could not sync a spool directory");
    }
    trace_step("sync", dir);
}

/// What the durable write did, in order, for the test that pins it.
#[cfg(test)]
fn trace_step(step: &'static str, path: &Path) {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    tests::STEPS.with(|s| s.borrow_mut().push(format!("{step} {name}")));
}
#[cfg(not(test))]
fn trace_step(_step: &'static str, _path: &Path) {}

/// Whether a directory under the spool root belongs to this spool's
/// `YYYY/MM/DD` layout — an all-digit name.
///
/// The spool may share its base directory with someone else's tree: the
/// radio-event spool lives at `<spool>/events`, and its batches are `*.json`
/// too. Every walk of this spool (listing, draining, eviction, pruning) goes
/// through this one test, so a foreign tree is never read as spooled calls —
/// once, the call drain posted each spooled event batch to Keyup as a
/// talkgroup-0 call and deleted it when Keyup refused. The same test keeps the
/// drain out of [`QUARANTINE_DIR`], which is walked on its own.
fn is_owned_dir(entry: &fs::DirEntry) -> bool {
    entry
        .file_name()
        .to_str()
        .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

/// The calls under `dir`'s `YYYY/MM/DD` tree, by sidecar mtime (then path, so
/// the order is total and stable).
fn oldest_first(dir: &Path) -> Vec<SpoolEntry> {
    let mut out = Vec::new();
    collect(dir, &mut out);
    out.sort_by(|a, b| {
        a.written_at
            .cmp(&b.written_at)
            .then_with(|| a.json.cmp(&b.json))
    });
    out
}

fn collect(dir: &Path, out: &mut Vec<SpoolEntry>) {
    let Ok(read) = fs::read_dir(dir) else {
        return;
    };
    for entry in read.flatten() {
        let path = entry.path();
        if path.is_dir() {
            if is_owned_dir(&entry) {
                collect(&path, out);
            }
            continue;
        }
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let json_len = entry.metadata().map(|m| m.len()).unwrap_or(0);
        let written_at = entry
            .metadata()
            .and_then(|m| m.modified())
            .unwrap_or(SystemTime::UNIX_EPOCH);
        let (audio, audio_len) = find_audio(&path);
        out.push(SpoolEntry {
            json: path,
            audio,
            bytes: json_len + audio_len,
            written_at,
        });
    }
}

/// What [`Spool::store`] may write a call's audio as.
const AUDIO_EXTENSIONS: [&str; 3] = ["mp3", "wav", "m4a"];

/// Whether `path` is a spool file that belongs to no call: a temporary file,
/// or audio with no sidecar beside it.
fn is_stray(path: &Path) -> bool {
    match path.extension().and_then(|e| e.to_str()) {
        Some("tmp") => true,
        Some(ext) => AUDIO_EXTENSIONS.contains(&ext) && !path.with_extension("json").exists(),
        None => false,
    }
}

/// The stray files under `dir`'s `YYYY/MM/DD` tree, each as an entry of its
/// own whose only file (`json`) is the stray itself.
fn collect_strays(dir: &Path, out: &mut Vec<SpoolEntry>) {
    let Ok(read) = fs::read_dir(dir) else {
        return;
    };
    for entry in read.flatten() {
        let path = entry.path();
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if meta.is_dir() {
            if is_owned_dir(&entry) {
                collect_strays(&path, out);
            }
        } else if is_stray(&path) {
            out.push(SpoolEntry {
                json: path,
                audio: None,
                bytes: meta.len(),
                written_at: meta.modified().unwrap_or_else(|_| SystemTime::now()),
            });
        }
    }
}

/// The audio file beside a sidecar, whichever format it was spooled in.
fn find_audio(json: &Path) -> (Option<PathBuf>, u64) {
    for ext in AUDIO_EXTENSIONS {
        let candidate = json.with_extension(ext);
        if let Ok(meta) = fs::metadata(&candidate) {
            if meta.is_file() {
                return (Some(candidate), meta.len());
            }
        }
    }
    (None, 0)
}

fn prune(dir: &Path, depth: usize) {
    let Ok(read) = fs::read_dir(dir) else {
        return;
    };
    for entry in read.flatten() {
        let path = entry.path();
        // Recurse only into the `YYYY/MM/DD` layout this spool writes:
        // pruning a directory this spool did not create once deleted the
        // event spool's base out from under its free-space sweep.
        if is_owned_dir(&entry) && path.is_dir() {
            prune(&path, depth + 1);
        }
    }
    if depth > 0 {
        let _ = fs::remove_dir(dir);
    }
}

/// Rebuild a [`FinishedCall`] from the sidecar written by
/// [`trunkd_call::sidecar_json`] — the reverse direction, used when the drain
/// pass retries a spooled call.
///
/// The audio is *not* part of it: [`FinishedCall::pcm`] comes back empty and
/// the encoded bytes are read from the file beside the sidecar and posted
/// as-is, so a spooled call is never re-encoded.
///
/// Returns `None` if the text is not a JSON object; every individual field
/// degrades to a default rather than failing, because a call with some
/// metadata missing is still worth uploading.
pub fn call_from_sidecar(text: &str) -> Option<FinishedCall> {
    let v: Value = serde_json::from_str(text).ok()?;
    let obj = v.as_object()?;

    let started_at_ms = obj
        .get("start_time_ms")
        .and_then(Value::as_i64)
        .or_else(|| {
            obj.get("start_time")
                .and_then(Value::as_i64)
                .map(|s| s * 1000)
        })
        .unwrap_or(0);
    let ended_at_ms = obj
        .get("stop_time_ms")
        .and_then(Value::as_i64)
        .or_else(|| {
            obj.get("stop_time")
                .and_then(Value::as_i64)
                .map(|s| s * 1000)
        })
        .unwrap_or(started_at_ms);

    let sources: Vec<SourceSegment> = obj
        .get("srcList")
        .and_then(Value::as_array)
        .map(|list| {
            list.iter()
                .filter_map(|e| {
                    Some(SourceSegment {
                        src: e.get("src").and_then(Value::as_u64)? as u32,
                        pos_s: e.get("pos").and_then(Value::as_f64).unwrap_or(0.0),
                        emergency: truthy(e.get("emergency")),
                        tag: e
                            .get("tag")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                            .map(str::to_owned),
                    })
                })
                .collect()
        })
        .unwrap_or_default();

    let frequencies: Vec<FrequencySegment> = obj
        .get("freqList")
        .and_then(Value::as_array)
        .map(|list| {
            list.iter()
                .filter_map(|e| {
                    Some(FrequencySegment {
                        freq_hz: e.get("freq").and_then(Value::as_u64)?,
                        pos_s: e.get("pos").and_then(Value::as_f64).unwrap_or(0.0),
                        len_s: e.get("len").and_then(Value::as_f64).unwrap_or(0.0),
                        error_count: e.get("error_count").and_then(Value::as_u64).unwrap_or(0)
                            as u32,
                        spike_count: e.get("spike_count").and_then(Value::as_u64).unwrap_or(0)
                            as u32,
                    })
                })
                .collect()
        })
        .unwrap_or_default();

    Some(FinishedCall {
        system: string(obj.get("short_name")).unwrap_or_default(),
        site: string(obj.get("site")).unwrap_or_default(),
        started_at_ms,
        ended_at_ms,
        frequency_hz: obj.get("freq").and_then(Value::as_u64).unwrap_or(0),
        talkgroup: obj.get("talkgroup").and_then(Value::as_u64).unwrap_or(0) as u32,
        // A private call's sidecar says so; every sidecar written before the
        // key existed (and every group call's) has no `call_kind` and loads as
        // the group call it is.
        call_kind: match obj.get("call_kind").and_then(Value::as_str) {
            Some("unit") => CallKind::Unit,
            _ => CallKind::Group,
        },
        target_radio: obj
            .get("target_radio_id")
            .and_then(Value::as_u64)
            .map(|v| v as u32),
        talkgroup_label: string(obj.get("talkgroup_group_tag")),
        source: obj
            .get("source")
            .and_then(Value::as_u64)
            .map(|v| v as u32)
            .or_else(|| sources.first().map(|s| s.src)),
        sources,
        frequencies,
        patches: obj
            .get("patched_talkgroups")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_u64)
                    .map(|v| v as u32)
                    .collect()
            })
            .unwrap_or_default(),
        emergency: truthy(obj.get("emergency")),
        encrypted: truthy(obj.get("encrypted")),
        algorithm: string(obj.get("algorithm")),
        key_id: obj.get("keyId").and_then(Value::as_u64).map(|v| v as u16),
        talker_alias: string(obj.get("talkerAlias")),
        source_wacn: obj
            .get("sourceWacn")
            .and_then(Value::as_u64)
            .map(|v| v as u32),
        source_system: obj
            .get("sourceSystem")
            .and_then(Value::as_u64)
            .map(|v| v as u16),
        nac: obj.get("nac").and_then(Value::as_u64).map(|v| v as u16),
        // Absent in every sidecar written before this field existed, and in
        // any written by a recorder with nothing to report; `SourceQuality`
        // defaults every member, so a partial object loads too.
        source_quality: obj
            .get("sourceQuality")
            .cloned()
            .and_then(|v| serde_json::from_value::<SourceQuality>(v).ok())
            .filter(|q| !q.is_empty()),
        // Absent unless direct-to-Broadcastify decided something about this
        // call before it was spooled. Reading it back is what stops the drain
        // pass registering the call with Broadcastify a second time.
        broadcastify: obj
            .get("broadcastify")
            .cloned()
            .and_then(|v| serde_json::from_value::<BroadcastifyOutcome>(v).ok()),
        // A conventional (analog) call's extras, so its retry is uploaded with
        // them; `None` for every digital sidecar.
        conventional: trunkd_call::conventional_from_sidecar(obj),
        // Measured when the call was assembled and written into the sidecar,
        // because the spooled copy is an MP3 and the PCM is long gone. A
        // sidecar written before the key existed reads as 0.0, which only ever
        // costs a retry its Broadcastify attempt — and that attempt was already
        // decided (and recorded above) before the call was spooled.
        speech_s: obj
            .get("speechS")
            .and_then(Value::as_f64)
            .filter(|v| v.is_finite() && *v >= 0.0)
            .unwrap_or(0.0) as f32,
        pcm: Vec::new(),
    })
}

fn string(v: Option<&Value>) -> Option<String> {
    v.and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

/// trunk-recorder writes flags as `0`/`1`; be liberal about booleans too.
fn truthy(v: Option<&Value>) -> bool {
    match v {
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_i64().unwrap_or(0) != 0,
        Some(Value::String(s)) => matches!(s.as_str(), "1" | "true" | "yes" | "on"),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use trunkd_call::CallBuilder;

    thread_local! {
        pub(super) static STEPS: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
    }

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let mut p = std::env::temp_dir();
            p.push(format!(
                "trunkd-spool-{tag}-{}-{:?}",
                std::process::id(),
                std::thread::current().id()
            ));
            let _ = fs::remove_dir_all(&p);
            fs::create_dir_all(&p).expect("temp dir");
            TempDir(p)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// The same grant heard at `site`: same system, talkgroup and millisecond,
    /// so the same [`FinishedCall::audio_stem`] at every site.
    fn heard_at(site: &str) -> FinishedCall {
        let mut c = call(1_788_012_000_123);
        c.site = site.to_owned();
        c
    }

    /// `(site, audio)` of every entry, sorted.
    fn contents(entries: &[SpoolEntry]) -> Vec<(String, Option<Vec<u8>>)> {
        let mut out: Vec<_> = entries
            .iter()
            .map(|e| {
                let text = fs::read_to_string(&e.json).expect("sidecar");
                let site = call_from_sidecar(&text).expect("a call").site;
                (site, e.audio.as_ref().map(|a| fs::read(a).expect("audio")))
            })
            .collect();
        out.sort();
        out
    }

    #[test]
    fn a_call_never_overwrites_a_waiting_one_of_the_same_name() {
        let dir = TempDir::new("namesakes");
        let spool = Spool::open(&dir.0, 1 << 30).expect("open");
        spool.store(&heard_at("A"), Some(b"a"), "mp3").expect("a");
        // An encrypted one has no audio, and must not pick up its namesake's.
        spool.store(&heard_at("B"), None, "mp3").expect("b");
        spool.store(&heard_at("C"), Some(b"c"), "wav").expect("c");
        let entries = spool.entries();
        assert_eq!(
            contents(&entries),
            [
                ("A".to_owned(), Some(b"a".to_vec())),
                ("B".to_owned(), None),
                ("C".to_owned(), Some(b"c".to_vec())),
            ]
        );
        for e in &entries {
            assert_eq!(e.started_at_ms(), Some(1_788_012_000_123), "{e:?}");
        }
        // The first keeps the plain name, which is also what earlier versions
        // wrote.
        let plain = format!("{}.json", heard_at("A").audio_stem());
        assert!(entries.iter().any(|e| e.json.ends_with(&plain)));

        // The same call again is not a namesake.
        spool.store(&heard_at("A"), Some(b"a"), "mp3").expect("a");
        assert_eq!(spool.entries().len(), 3);
    }

    #[test]
    fn holds_means_this_call_not_one_of_the_same_name() {
        let dir = TempDir::new("namesakes-holds");
        let spool = Spool::open(&dir.0, 1 << 30).expect("open");
        spool.store(&heard_at("A"), Some(b"a"), "mp3").expect("a");
        assert!(spool.holds(&heard_at("A")));
        assert!(!spool.holds(&heard_at("B")), "B is nowhere on disk");
        spool.store(&heard_at("B"), Some(b"b"), "mp3").expect("b");
        let first = spool
            .entries()
            .into_iter()
            .find(|e| contents(std::slice::from_ref(e))[0].0 == "A")
            .expect("A");
        spool.remove(&first);
        assert!(spool.holds(&heard_at("B")), "though the plain name is gone");
    }

    #[test]
    fn a_quarantined_call_is_not_overwritten_by_its_namesake() {
        let dir = TempDir::new("namesakes-quarantine");
        let spool = Spool::open(&dir.0, 1 << 30).expect("open");
        for site in ["A", "B"] {
            let audio = site.as_bytes();
            spool
                .store(&heard_at(site), Some(audio), "mp3")
                .expect(site);
            // One at a time, so each has the plain name in the spool.
            for e in spool.entries() {
                spool.quarantine(&e).expect("quarantine");
            }
        }
        spool
            .store_quarantined(&heard_at("C"), Some(b"C"), "mp3")
            .expect("c");
        // Nor by a stray that was never theirs.
        let stray = dir
            .0
            .join("2026/08/29")
            .join(format!("{}.mp3", heard_at("A").audio_stem()));
        fs::create_dir_all(stray.parent().expect("parent")).expect("dir");
        fs::write(&stray, b"stray").expect("write");
        let mut strays = Vec::new();
        collect_strays(&dir.0, &mut strays);
        assert_eq!(strays.len(), 1);
        let moved = spool.quarantine(&strays[0]).expect("quarantine");
        assert_eq!(fs::read(moved).expect("read"), b"stray");
        assert_eq!(
            contents(&spool.quarantined()),
            ["A", "B", "C"].map(|s| (s.to_owned(), Some(s.as_bytes().to_vec())))
        );
    }

    #[test]
    fn namesakes_stored_at_the_same_moment_are_both_kept() {
        for round in 0..50 {
            let dir = TempDir::new(&format!("namesakes-race-{round}"));
            let spool = Spool::open(&dir.0, 1 << 30).expect("open");
            let gate = std::sync::Barrier::new(2);
            std::thread::scope(|s| {
                for site in ["A", "B"] {
                    let (spool, gate) = (spool.clone(), &gate);
                    s.spawn(move || {
                        gate.wait();
                        let audio = site.as_bytes();
                        spool
                            .store(&heard_at(site), Some(audio), "mp3")
                            .expect(site);
                    });
                }
            });
            assert_eq!(
                contents(&spool.entries()),
                ["A", "B"].map(|s| (s.to_owned(), Some(s.as_bytes().to_vec())))
            );
        }
    }

    #[test]
    fn prune_leaves_a_sibling_tree_it_does_not_own_alone() {
        // The radio-event spool lives at `<spool>/events`; pruning it away
        // left its free-space sweep measuring a path that no longer existed.
        let dir = TempDir::new("prune-foreign");
        let spool = Spool::open(&dir.0, 1 << 30).expect("open");
        let foreign = dir.0.join("events");
        fs::create_dir_all(&foreign).expect("foreign dir");
        let empty_date = dir.0.join("2026").join("09").join("01");
        fs::create_dir_all(&empty_date).expect("date dirs");
        spool.prune_empty_dirs();
        assert!(!empty_date.exists(), "its own empty date dirs go");
        assert!(foreign.exists(), "a tree it did not create stays");
    }

    /// A call spool with two real calls and the radio-event spool nested at
    /// `<spool>/events`, as the recorder lays them out.
    fn spool_beside_an_event_spool(dir: &Path, cap: u64) -> (Spool, crate::events::EventSpool) {
        let spool = Spool::open(dir, cap).expect("open");
        let events = crate::events::EventSpool::open(dir.join("events"), 1 << 30).expect("events");
        let audio = vec![0u8; 4096];
        for i in 0..2 {
            let call = call(1_788_012_000_123 + i * 86_400_000);
            spool.store(&call, Some(&audio), "mp3").expect("store");
        }
        // A batch body is a JSON object, which `call_from_sidecar` would
        // happily read as a talkgroup-0 call.
        let body = r#"{"site":{"system":"S"},"events":[{"kind":"affiliation"}]}"#;
        events.store(body, 1_788_012_000_500, 0).expect("batch");
        events.store(body, 1_788_098_400_500, 1).expect("batch");
        (spool, events)
    }

    #[test]
    fn the_event_spool_nested_under_the_call_spool_is_not_calls() {
        let dir = TempDir::new("events-nested");
        let (spool, events) = spool_beside_an_event_spool(&dir.0, 1 << 30);
        let entries = spool.entries();
        assert_eq!(entries.len(), 2, "only the calls: {entries:?}");
        assert!(entries
            .iter()
            .all(|e| !e.json.starts_with(events.dir()) && e.audio.is_some()));
        let calls: u64 = entries.iter().map(|e| e.bytes).sum();
        assert_eq!(spool.total_bytes(), calls, "event bytes are not counted");
        assert_eq!(events.entries().len(), 2);
    }

    #[test]
    fn eviction_and_pruning_never_touch_the_event_spool() {
        let dir = TempDir::new("events-evict");
        // A cap nothing fits under: every call goes, and only calls.
        let (spool, events) = spool_beside_an_event_spool(&dir.0, 1);
        let before = events.entries();
        let sweep = spool.enforce_limits();
        assert_eq!(sweep.cap_evicted, 2);
        assert_eq!(sweep.bytes, 0);
        spool.prune_empty_dirs();
        assert!(spool.entries().is_empty());
        let after = events.entries();
        assert_eq!(after.len(), 2, "the event backlog survives");
        assert!(before.iter().all(|e| e.path.is_file()));
    }

    #[test]
    fn a_quarantined_call_leaves_the_drain_but_not_the_disk_budget() {
        let dir = TempDir::new("quarantine");
        let (spool, events) = spool_beside_an_event_spool(&dir.0, 1 << 30);
        let before = spool.entries();
        assert_eq!(before.len(), 2);

        let dest = spool.quarantine(&before[0]).expect("quarantine");
        assert!(dest.starts_with(dir.0.join(QUARANTINE_DIR)));
        assert!(dest.ends_with(before[0].json.strip_prefix(&dir.0).unwrap()));
        assert!(!before[0].json.exists() && !before[0].audio.as_ref().unwrap().exists());

        // The drain's walk skips it, like it skips the event spool.
        let entries = spool.entries();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].json, before[1].json);
        let q = spool.quarantined();
        assert_eq!(q.len(), 1);
        assert_eq!(q[0].json, dest);
        assert!(q[0].audio.is_some(), "the audio moved with it");
        assert_eq!(q[0].bytes, before[0].bytes);

        // Pruning keeps the quarantine root and the files in it.
        spool.prune_empty_dirs();
        assert!(dest.is_file());

        // It still counts against the cap, and goes first.
        let one_call = before[1].bytes;
        let capped = Spool::open(&dir.0, one_call).expect("reopen");
        let sweep = capped.enforce_limits();
        assert_eq!(sweep.cap_evicted, 1);
        assert_eq!(sweep.bytes, one_call);
        assert!(capped.quarantined().is_empty(), "the quarantined call went");
        assert_eq!(capped.entries().len(), 1, "the drainable one stayed");
        capped.prune_empty_dirs();
        assert!(dir.0.join(QUARANTINE_DIR).is_dir(), "the root stays");
        assert_eq!(events.entries().len(), 2, "the event spool is untouched");
    }

    fn call(started_at_ms: i64) -> FinishedCall {
        let mut b = CallBuilder::new(
            "Example Network",
            "Site 1",
            started_at_ms,
            852_137_500,
            52101,
        );
        b.set_talkgroup_label(Some("PD DISPATCH".into()));
        b.set_nac(Some(659));
        b.set_patches(vec![19282]);
        b.talker(9_000_011, started_at_ms, true, Some("UNIT_313".into()));
        // Loud enough to measure: half a second of speech in a one-second call.
        b.push_pcm(
            &(0..4000)
                .map(|i| if i % 2 == 0 { 4000 } else { -4000 })
                .collect::<Vec<i16>>(),
        );
        b.push_pcm(&[0i16; 4000]);
        b.finish(started_at_ms + 1000)
    }

    #[test]
    fn stores_under_the_utc_date_and_renames_into_place() {
        let dir = TempDir::new("store");
        let spool = Spool::open(&dir.0, 1 << 20).expect("open");
        // 1788012000123 ms = 2026-08-29T14:00:00.123Z
        let call = call(1_788_012_000_123);
        spool.store(&call, Some(b"MP3BYTES"), "mp3").expect("store");

        let day = dir.0.join("2026/08/29");
        let stem = "Example-Network_52101_1788012000123";
        assert!(day.join(format!("{stem}.mp3")).is_file());
        assert!(day.join(format!("{stem}.json")).is_file());
        // No temporary files survive.
        let leftovers: Vec<_> = fs::read_dir(&day)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.contains("tmp"))
            .collect();
        assert!(leftovers.is_empty(), "left {leftovers:?}");
    }

    #[test]
    fn a_stored_call_is_synced_before_and_after_each_rename() {
        let dir = TempDir::new("sync");
        let spool = Spool::open(&dir.0, 1 << 20).expect("open");
        let root = dir.0.file_name().unwrap().to_string_lossy().into_owned();
        STEPS.with(|s| s.borrow_mut().clear());
        spool
            .store(&call(1_788_012_000_123), Some(b"MP3BYTES"), "mp3")
            .expect("store");
        let steps = STEPS.with(|s| s.borrow().clone());
        let stem = "Example-Network_52101_1788012000123";
        assert_eq!(
            steps,
            [
                // The new day's directories.
                "sync 08".to_owned(),
                "sync 2026".to_owned(),
                format!("sync {root}"),
                // The audio, then the sidecar that makes it a call.
                format!("sync {stem}.mp3.tmp"),
                format!("rename {stem}.mp3"),
                "sync 29".to_owned(),
                format!("sync {stem}.json.tmp"),
                format!("rename {stem}.json"),
                "sync 29".to_owned(),
            ]
        );
    }

    #[test]
    fn a_store_survives_the_worker_pruning_its_directory() {
        // The call thread stores straight to disk when the upload queue is
        // full, while the uplink worker prunes empty date directories.
        let dir = TempDir::new("store-vs-prune");
        let spool = Spool::open(dir.0.clone(), 1 << 30).expect("open");
        let done = std::sync::atomic::AtomicBool::new(false);
        let failed = std::thread::scope(|s| {
            s.spawn(|| {
                while !done.load(Ordering::Relaxed) {
                    spool.prune_empty_dirs();
                }
            });
            let mut failed = 0;
            for _ in 0..100 {
                // Metadata only, and deleted again: every store starts from a
                // directory the pruner is about to remove.
                failed += u32::from(spool.store(&call(0), None, "mp3").is_err());
                for entry in spool.entries() {
                    spool.remove(&entry);
                }
            }
            done.store(true, Ordering::Relaxed);
            failed
        });
        assert_eq!(failed, 0, "stores that lost their call");
    }

    #[test]
    fn a_failed_sync_is_counted_and_the_call_is_kept() {
        let dir = TempDir::new("sync-fails");
        let failures = Metrics::new().counter("t");
        let mut spool = Spool::open(&dir.0, 1 << 20)
            .expect("open")
            .with_sync_failures(failures.clone());
        spool.sync_file = |_| Err(io::Error::other("no sync here"));
        spool
            .store(&call(1_788_012_000_123), Some(b"MP3BYTES"), "mp3")
            .expect("the call is written all the same");
        let entries = spool.entries();
        assert_eq!(entries.len(), 1);
        let audio = entries[0].audio.as_ref().expect("audio");
        assert_eq!(fs::read(audio).unwrap(), b"MP3BYTES");
        assert_eq!(failures.get(), 2, "audio and sidecar");
    }

    #[test]
    fn encrypted_call_spools_the_sidecar_alone() {
        let dir = TempDir::new("enc");
        let spool = Spool::open(&dir.0, 1 << 20).expect("open");
        let mut b = CallBuilder::new("S", "T", 1_788_012_000_000, 851_000_000, 7);
        b.set_encryption(Some("AES-256".into()), Some(42));
        let call = b.finish(1_788_012_002_000);
        spool.store(&call, None, "mp3").expect("store");

        let entries = spool.entries();
        assert_eq!(entries.len(), 1);
        assert!(entries[0].audio.is_none());
    }

    #[test]
    fn round_trips_a_call_through_its_sidecar() {
        let original = call(1_788_012_000_123);
        let back = call_from_sidecar(&sidecar_json(&original)).expect("parses");
        assert_eq!(back.system, original.system);
        assert_eq!(back.site, original.site);
        assert_eq!(back.started_at_ms, original.started_at_ms);
        assert_eq!(back.ended_at_ms, original.ended_at_ms);
        assert_eq!(back.frequency_hz, original.frequency_hz);
        assert_eq!(back.talkgroup, original.talkgroup);
        assert_eq!(back.talkgroup_label, original.talkgroup_label);
        assert_eq!(back.source, original.source);
        assert_eq!(back.sources, original.sources);
        assert_eq!(back.frequencies, original.frequencies);
        assert_eq!(back.patches, original.patches);
        assert_eq!(back.emergency, original.emergency);
        assert_eq!(back.nac, original.nac);
        // Measured from PCM the spooled copy no longer has, so it rides in the
        // sidecar: a retry must not read as a silent call.
        assert_eq!(original.speech_s, 0.5);
        assert_eq!(back.speech_s, original.speech_s);
        assert!(back.pcm.is_empty());
        assert_eq!(back.audio_stem(), original.audio_stem());
    }

    #[test]
    fn round_trips_an_encrypted_call() {
        let mut b = CallBuilder::new("S", "T", 1_788_012_000_000, 851_000_000, 7);
        b.set_encryption(Some("AES-256".into()), Some(42));
        b.set_talker_alias(Some("MEDIC 1".into()));
        let original = b.finish(1_788_012_002_000);
        let back = call_from_sidecar(&sidecar_json(&original)).expect("parses");
        assert!(back.encrypted);
        assert_eq!(back.algorithm.as_deref(), Some("AES-256"));
        assert_eq!(back.key_id, Some(42));
        assert_eq!(back.talker_alias.as_deref(), Some("MEDIC 1"));
    }

    #[test]
    fn round_trips_source_quality_so_a_retry_reports_the_same_facts() {
        // The whole point of spooling: a call that waited out an outage must be
        // re-offered with exactly the quality facts it would have carried live,
        // or a best-source negotiation would rank the retry below a rival copy
        // for no reason but the delay.
        let mut b = CallBuilder::new("S", "T", 1_788_012_000_000, 851_000_000, 7);
        b.set_instance(Some("rec-north-01".into()));
        b.set_rssi_dbfs(Some(-38.4));
        for i in 0..100 {
            b.push_voice_frame(&[3i16; 160], i % 20 == 0);
        }
        let original = b.finish(1_788_012_002_000);
        let back = call_from_sidecar(&sidecar_json(&original)).expect("parses");
        assert_eq!(back.source_quality, original.source_quality);
        let q = back
            .source_quality
            .expect("quality survived the round trip");
        assert_eq!(q.instance.as_deref(), Some("rec-north-01"));
        assert_eq!(q.voice_frames, 100);
        assert_eq!(q.bad_frames, 5);
        assert_eq!(q.rssi_dbfs, Some(-38.4));
    }

    #[test]
    fn the_broadcastify_verdict_survives_the_spool_so_a_retry_never_re_registers() {
        // The whole reason the verdict is persisted: the drain pass re-POSTs a
        // spooled call to Keyup, and the outcome that comes back with it must
        // be the one the live attempt produced — not a second registration
        // days after the call.
        let mut original = call(1_788_012_000_123);
        original.broadcastify = Some(trunkd_call::BroadcastifyOutcome {
            outcome: "uploaded".into(),
            code: Some(0),
            response: None,
            remote_id: Some("abc123".into()),
            holder: None,
        });
        let back = call_from_sidecar(&sidecar_json(&original)).expect("parses");
        assert_eq!(back.broadcastify, original.broadcastify);

        // And a call the feature never looked at comes back with nothing, as
        // does every sidecar written before the key existed.
        let plain = call(1_788_012_000_123);
        assert_eq!(
            call_from_sidecar(&sidecar_json(&plain))
                .expect("parses")
                .broadcastify,
            None
        );
    }

    #[test]
    fn a_sidecar_written_before_source_quality_existed_still_loads() {
        // An upgrade must not strand what the previous binary left on disk.
        let original = call(1_788_012_000_123);
        let mut v: Value = serde_json::from_str(&sidecar_json(&original)).expect("valid json");
        v.as_object_mut().expect("object").remove("sourceQuality");
        let back = call_from_sidecar(&v.to_string()).expect("an older sidecar still parses");
        assert!(back.source_quality.is_none());
        assert_eq!(back.talkgroup, original.talkgroup);
        assert_eq!(back.sources, original.sources);
    }

    #[test]
    fn a_sidecar_whose_quality_is_unreadable_still_yields_a_call() {
        // Every other field degrades to a default rather than failing the call;
        // this one must too.
        let original = call(1_788_012_000_123);
        let mut v: Value = serde_json::from_str(&sidecar_json(&original)).expect("valid json");
        v.as_object_mut()
            .expect("object")
            .insert("sourceQuality".into(), Value::String("nonsense".into()));
        let back = call_from_sidecar(&v.to_string()).expect("the call still parses");
        assert!(back.source_quality.is_none());
        assert_eq!(back.talkgroup, original.talkgroup);
    }

    #[test]
    fn rejects_text_that_is_not_a_json_object() {
        assert!(call_from_sidecar("not json").is_none());
        assert!(call_from_sidecar("[1,2,3]").is_none());
    }

    #[test]
    fn cap_evicts_oldest_first() {
        let dir = TempDir::new("cap");
        let audio = vec![0u8; 4096];
        // Cap fits roughly two entries.
        let spool = Spool::open(&dir.0, 10_000).expect("open");
        for i in 0..4 {
            let call = call(1_788_012_000_123 + i * 86_400_000);
            spool.store(&call, Some(&audio), "mp3").expect("store");
            // mtime granularity is coarse on some filesystems; entries() breaks
            // ties by path, and the paths here sort by date.
        }
        let sweep = spool.enforce_limits();
        assert!(sweep.cap_evicted >= 2, "evicted {}", sweep.cap_evicted);
        assert_eq!(sweep.floor_evicted, 0, "no floor is configured");
        assert!(sweep.bytes <= 10_000, "remaining {}", sweep.bytes);
        let left = spool.entries();
        assert!(!left.is_empty());
        // The survivors are the newest ones: the first call spooled is gone.
        assert!(left
            .iter()
            .all(|e| !e.json.to_string_lossy().contains("1788012000123")));
    }

    #[test]
    fn entries_are_oldest_first_and_remove_deletes_both_files() {
        let dir = TempDir::new("entries");
        let spool = Spool::open(&dir.0, 1 << 20).expect("open");
        spool
            .store(&call(1_788_012_000_123), Some(b"a"), "mp3")
            .expect("store");
        spool
            .store(&call(1_788_098_400_123), Some(b"b"), "mp3")
            .expect("store");
        let entries = spool.entries();
        assert_eq!(entries.len(), 2);
        assert!(entries[0].json.to_string_lossy().contains("1788012000123"));
        assert_eq!(entries[0].started_at_ms(), Some(1_788_012_000_123));
        spool.remove(&entries[0]);
        assert!(!entries[0].json.exists());
        assert!(!entries[0].audio.as_ref().unwrap().exists());
        assert_eq!(spool.entries().len(), 1);
        spool.prune_empty_dirs();
        assert!(!dir.0.join("2026/08/29").exists());
        assert!(dir.0.exists());
    }

    #[test]
    fn a_sidecar_that_cannot_be_deleted_keeps_its_audio() {
        // The order a kill in between relies on: audio alone is a stray the
        // sweep collects, a sidecar alone would be posted as a broken call.
        let dir = TempDir::new("remove-order");
        let spool = Spool::open(&dir.0, 1 << 20).expect("open");
        spool
            .store(&call(1_788_012_000_123), Some(b"a"), "mp3")
            .expect("store");
        let entry = spool.entries().remove(0);
        // `remove_file` refuses a directory.
        fs::remove_file(&entry.json).unwrap();
        fs::create_dir(&entry.json).unwrap();
        spool.remove(&entry);
        assert!(entry.audio.unwrap().is_file());
    }

    /// Backdate a file's mtime.
    fn age(path: &Path, by: Duration) {
        fs::File::options()
            .write(true)
            .open(path)
            .and_then(|f| f.set_modified(SystemTime::now() - by))
            .expect("set mtime");
    }

    #[test]
    fn old_strays_are_quarantined_and_everything_else_is_left() {
        let dir = TempDir::new("strays");
        let spool = Spool::open(&dir.0, 1 << 20).expect("open");
        spool
            .store(&call(1_788_012_000_123), Some(b"whole"), "mp3")
            .expect("store");
        let day = dir.0.join("2026/08/29");
        let old = STRAY_AGE + Duration::from_secs(60);
        for name in [
            "lost_1_1.mp3",
            "lost_2_2.wav",
            "cut_3_3.mp3.tmp",
            "cut_4_4.json.tmp",
        ] {
            fs::write(day.join(name), b"stray").unwrap();
            age(&day.join(name), old);
        }
        // Too young: a store may be between its two renames.
        for name in ["new_5_5.mp3", "new_6_6.json.tmp"] {
            fs::write(day.join(name), b"young").unwrap();
        }
        // A whole call is never a stray, however old; nor is a foreign file.
        let whole = spool.entries().remove(0);
        age(&whole.json, old);
        age(whole.audio.as_ref().unwrap(), old);
        fs::write(day.join("notes.txt"), b"mine").unwrap();
        age(&day.join("notes.txt"), old);

        assert_eq!(spool.quarantine_strays(), 4);
        assert_eq!(spool.quarantine_strays(), 0, "once");
        let q = dir.0.join(QUARANTINE_DIR).join("2026/08/29");
        assert_eq!(fs::read_dir(&q).unwrap().count(), 4);
        assert!(day.join("new_5_5.mp3").is_file() && day.join("new_6_6.json.tmp").is_file());
        assert!(day.join("notes.txt").is_file());
        assert_eq!(spool.entries().len(), 1);
        assert!(spool.entries()[0].audio.is_some());

        // Strays in quarantine count towards the cap and go before any call.
        let bytes = spool.total_bytes();
        assert_eq!(spool.enforce_limits().bytes, bytes + 4 * 5);
        let capped = Spool::open(&dir.0, bytes).expect("reopen");
        assert_eq!(capped.enforce_limits().cap_evicted, 4);
        assert_eq!(fs::read_dir(&q).unwrap().count(), 0);
        assert_eq!(capped.entries().len(), 1);
    }

    #[test]
    fn a_stray_rejoins_the_sidecar_already_in_quarantine() {
        // A kill between `quarantine`'s two renames.
        let dir = TempDir::new("stray-rejoins");
        let spool = Spool::open(&dir.0, 1 << 20).expect("open");
        spool
            .store(&call(1_788_012_000_123), Some(b"audio"), "mp3")
            .expect("store");
        let mut entry = spool.entries().remove(0);
        let audio = entry.audio.take().expect("audio");
        spool.quarantine(&entry).expect("the sidecar only");
        age(&audio, STRAY_AGE * 2);
        assert_eq!(spool.quarantine_strays(), 1);
        let q = spool.quarantined();
        assert_eq!(q.len(), 1);
        assert!(q[0].audio.is_some());
    }

    /// Free-space sources for the floor tests. A `fn` pointer cannot close over
    /// a value, so each fake is its own function — which is also the clearest
    /// way to say what disk it is pretending to be.
    fn plenty_free(_: &Path) -> io::Result<u64> {
        Ok(100_000_000)
    }

    /// A volume 1 KiB short of a 5 KiB floor: one eviction should recover it.
    fn nearly_full(_: &Path) -> io::Result<u64> {
        Ok(4_096)
    }

    fn statvfs_broken(_: &Path) -> io::Result<u64> {
        Err(io::Error::new(io::ErrorKind::PermissionDenied, "no"))
    }

    /// Four calls of ~4 KiB each; the returned spool has a huge byte cap so
    /// only the floor can evict.
    fn spool_with_four_calls(dir: &Path, cap: u64) -> Spool {
        let spool = Spool::open(dir, cap).expect("open");
        let audio = vec![0u8; 4096];
        for i in 0..4 {
            let call = call(1_788_012_000_123 + i * 86_400_000);
            spool.store(&call, Some(&audio), "mp3").expect("store");
        }
        spool
    }

    #[test]
    fn the_floor_evicts_oldest_first_and_stops_once_free_space_recovers() {
        let dir = TempDir::new("floor");
        let spool = spool_with_four_calls(&dir.0, u64::MAX)
            .with_min_free_bytes(5_000)
            .with_free_space_source(nearly_full);
        let before = spool.entries();
        assert_eq!(before.len(), 4);

        let sweep = spool.enforce_limits();
        assert_eq!(sweep.cap_evicted, 0, "the cap is effectively infinite");
        // 4096 free + one ~4 KiB call deleted clears the 5000-byte floor.
        assert_eq!(sweep.floor_evicted, 1, "one eviction is enough");
        assert!(sweep.free_bytes.unwrap() >= 5_000);

        let left = spool.entries();
        assert_eq!(left.len(), 3);
        // The one that went is the oldest.
        assert!(!before[0].json.exists());
        assert_eq!(left[0].json, before[1].json);
    }

    #[test]
    fn a_floor_the_whole_spool_could_not_reach_evicts_nothing() {
        let dir = TempDir::new("floor-unreachable");
        // 4096 bytes free plus ~16 KiB of calls never makes a 1 MB floor:
        // something else filled the volume, and the calls are not the cure.
        let spool = spool_with_four_calls(&dir.0, u64::MAX)
            .with_min_free_bytes(1_000_000)
            .with_free_space_source(nearly_full);
        let sweep = spool.enforce_limits();
        assert_eq!(sweep.floor_evicted, 0);
        assert!(sweep.floor_unreachable);
        assert_eq!(spool.entries().len(), 4);

        // Nor does storing one more, which is how an outage used to lose
        // every call the moment it was written.
        spool
            .store(&call(1_788_500_000_123), Some(&[0u8; 4096]), "mp3")
            .expect("store");
        let sweep = spool.enforce_after_store();
        assert!(sweep.floor_unreachable);
        assert_eq!(sweep.evicted(), 0);
        assert_eq!(spool.entries().len(), 5);
    }

    #[test]
    fn a_store_within_the_limits_does_not_walk_the_spool() {
        let dir = TempDir::new("no-walk");
        let spool = spool_with_four_calls(&dir.0, 1 << 20);
        let known = spool.enforce_limits().bytes;
        // A call this handle never heard about: only a walk can find it.
        let other = Spool::open(&dir.0, 1 << 20).expect("open");
        let foreign = other
            .store(&call(1_788_500_000_123), Some(&[0u8; 4096]), "mp3")
            .expect("store");
        let own = spool
            .store(&call(1_788_600_000_123), Some(&[0u8; 4096]), "mp3")
            .expect("store");
        assert_eq!(spool.enforce_after_store().bytes, known + own, "no walk");
        assert_eq!(spool.enforce_limits().bytes, known + own + foreign);
        // A removal is tracked too.
        let first = spool.entries().remove(0);
        spool.remove(&first);
        assert_eq!(
            spool.enforce_after_store().bytes,
            known + own + foreign - first.bytes
        );
    }

    #[test]
    fn a_store_over_the_cap_still_evicts_at_once() {
        let dir = TempDir::new("walk-over-cap");
        let spool = spool_with_four_calls(&dir.0, 10_000);
        let sweep = spool.enforce_after_store();
        assert_eq!(sweep.cap_evicted, 2);
        assert!(sweep.bytes <= 10_000);
        assert_eq!(spool.entries().len(), 2);
    }

    #[test]
    fn a_store_under_a_reachable_floor_still_evicts_at_once() {
        let dir = TempDir::new("walk-under-floor");
        let spool = spool_with_four_calls(&dir.0, u64::MAX)
            .with_min_free_bytes(5_000)
            .with_free_space_source(nearly_full);
        assert_eq!(spool.enforce_after_store().floor_evicted, 1);
    }

    #[test]
    fn a_free_space_reading_that_fails_evicts_nothing() {
        let dir = TempDir::new("floor-err");
        let spool = spool_with_four_calls(&dir.0, u64::MAX)
            .with_min_free_bytes(u64::MAX)
            .with_free_space_source(statvfs_broken);
        let sweep = spool.enforce_limits();
        assert_eq!(
            sweep.evicted(),
            0,
            "a bad reading is never a reason to delete"
        );
        assert_eq!(sweep.free_bytes, None);
        assert_eq!(spool.entries().len(), 4);
    }

    #[test]
    fn a_healthy_volume_leaves_the_spool_alone() {
        let dir = TempDir::new("floor-ok");
        let spool = spool_with_four_calls(&dir.0, u64::MAX)
            .with_min_free_bytes(5_000)
            .with_free_space_source(plenty_free);
        let sweep = spool.enforce_limits();
        assert_eq!(sweep.evicted(), 0);
        assert_eq!(sweep.free_bytes, Some(100_000_000));
        assert_eq!(spool.entries().len(), 4);
    }

    #[test]
    fn the_cap_runs_first_and_the_floor_picks_up_where_it_left_off() {
        let dir = TempDir::new("cap-and-floor");
        // ~4 KiB per call: a 10 KiB cap leaves two, and the floor then wants
        // one more (4096 free + ~4 KiB >= 8000).
        let spool = spool_with_four_calls(&dir.0, 10_000)
            .with_min_free_bytes(8_000)
            .with_free_space_source(nearly_full);
        let sweep = spool.enforce_limits();
        assert_eq!(sweep.cap_evicted, 2, "10 KiB cap over four ~4 KiB calls");
        assert_eq!(sweep.floor_evicted, 1);
        assert_eq!(spool.entries().len(), 1, "the newest call survives");
        assert!(sweep.bytes <= 10_000);
    }

    #[test]
    fn a_sweep_with_nothing_spooled_is_harmless() {
        let dir = TempDir::new("floor-idle");
        let spool = Spool::open(&dir.0, 1 << 20)
            .expect("open")
            .with_min_free_bytes(u64::MAX)
            .with_free_space_source(nearly_full);
        let sweep = spool.enforce_limits();
        assert_eq!(sweep.evicted(), 0);
        assert_eq!(sweep.bytes, 0);
        assert_eq!(sweep.free_bytes, Some(4_096));
    }
}
