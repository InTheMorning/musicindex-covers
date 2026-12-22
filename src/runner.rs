use std::{
    collections::{HashMap, HashSet},
    fs::{self, File},
    io::{self, ErrorKind},
    path::{Path, PathBuf},
    thread,
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use chrono::{DateTime, Utc};
use musicindex_fetch_guard::GuardError;
use musicindex_runner_common::{files::write_atomic, index::IndexReader, settings::setting};
use url::Url;

use crate::{
    COPY_RULES, DecodeLimits, DecodeOutcome, SIDES, SideResult, State,
    catalog::{self, Catalog, Feed, Group},
    limits::FeedLimits,
    output_dir, run_decode,
    state::{Cover, Frames, TrackState, host, valid_key},
};

const DAY: i64 = 86_400;
const HOUR: i64 = 3_600;
const WEEK: i64 = 7 * DAY;
const TRACK_LIMIT: usize = 1_000;
const TRACK_RESERVE: usize = 200;
const COPY_NAMES: [&str; 2] = ["192.webp", "512.webp"];
const MISSING_COPIES: &str = "The decoder did not give both copies.";
const SELF_TEST_ORIGINALS: [(&str, &str, &[u8]); 4] = [
    ("GIF", "check.gif", include_bytes!("self_test/check.gif")),
    ("JPEG", "check.jpg", include_bytes!("self_test/check.jpg")),
    ("PNG", "check.png", include_bytes!("self_test/check.png")),
    ("WebP", "check.webp", include_bytes!("self_test/check.webp")),
];

/// Gives the key of an original URL.
pub trait CoverKeys {
    /// Uses the URL text as given. Returns 32 lowercase hexadecimal digits.
    fn key(&self, cover_url: &str) -> String;
}

/// The HTTP validators and the URL that gave them.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Validators {
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    pub url: Option<String>,
}

impl Validators {
    /// Tells if a request can have a condition with these values.
    pub(crate) fn usable(&self) -> bool {
        self.url.is_some() && (self.etag.is_some() || self.last_modified.is_some())
    }
}

/// The result of an HTTP download for an original.
#[derive(Debug, Eq, PartialEq)]
pub enum OriginalOutcome {
    Body {
        etag: Option<String>,
        last_modified: Option<String>,
        validator_url: Option<String>,
    },
    NotModified,
    Throttled {
        host: String,
        retry_after: Option<Duration>,
    },
    Failed(String),
}

/// Downloads originals for the runner.
pub trait Originals {
    /// Writes the body to the target file.
    ///
    /// Send validators only to their stored URL. Skip a redirect hop to a stopped host.
    /// Wait 500 milliseconds after each redirect answer.
    fn download(
        &mut self,
        url: &str,
        validators: Option<&Validators>,
        target: &Path,
        stopped_hosts: &HashSet<String>,
    ) -> OriginalOutcome;
}

/// Decodes an original and writes its two copies in `output_dir(original)`.
pub trait Decoder {
    /// Gives the outcome of the decode.
    fn decode(&self, original: &Path) -> DecodeOutcome;
}

/// Uses the cover runner binary to decode with the production limits.
#[derive(Clone, Copy, Debug, Default)]
pub struct ProcessDecoder;

impl Decoder for ProcessDecoder {
    fn decode(&self, original: &Path) -> DecodeOutcome {
        run_decode(original, &DecodeLimits::default())
    }
}

/// The settings and limits for one run.
#[derive(Clone, Debug)]
pub struct RunOptions {
    pub index_base: Url,
    pub work_dir: PathBuf,
    pub index_pause: Duration,
    pub index_retry_pause: Duration,
    pub original_pause: Duration,
    pub max_copy_bytes: u64,
    pub min_free_bytes: u64,
    pub max_feed_bytes: u64,
    pub max_pair_bytes: u64,
    pub new_feed_covers_time: Duration,
    pub new_track_covers_time: Duration,
    pub check_time: Duration,
    pub feed_time: Duration,
}

impl RunOptions {
    /// Uses the production limits and reads the work folder from `COVERS_WORK`.
    pub fn new(index_base: Url) -> Self {
        Self {
            index_base,
            work_dir: setting("COVERS_WORK", "/state/work").into(),
            index_pause: Duration::from_millis(500),
            index_retry_pause: Duration::from_secs(30),
            original_pause: Duration::from_millis(500),
            max_copy_bytes: 2 * (1 << 30),
            min_free_bytes: 5 * (1 << 30),
            max_feed_bytes: 64 * (1 << 20),
            max_pair_bytes: 5 * (1 << 20),
            new_feed_covers_time: Duration::from_secs(30 * 60),
            new_track_covers_time: Duration::from_secs(20 * 60),
            check_time: Duration::from_secs(10 * 60),
            feed_time: Duration::from_secs(5 * 60),
        }
    }
}

impl Default for RunOptions {
    fn default() -> Self {
        Self::new(
            Url::parse("https://api.musicindex.org").expect("The default index URL is valid."),
        )
    }
}

/// The result of one run.
#[derive(Debug, Default)]
pub struct RunReport {
    pub lists_complete: bool,
    pub index_throttled: bool,
    pub track_reads: usize,
    pub downloads: usize,
    pub published: usize,
    pub removed: usize,
    pub skipped_for_time: usize,
    pub skipped_for_feed_limit: usize,
    pub disk_limit: Option<DiskLimit>,
    pub issues: Vec<String>,
    pub error: Option<anyhow::Error>,
}

/// The first disk limit that stopped downloads or publication.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DiskLimit {
    CopyBytes,
    FreeSpace,
}

/// The inputs for one sequential run.
pub struct RunInputs<'a> {
    pub keys: &'a dyn CoverKeys,
    pub originals: &'a mut dyn Originals,
    pub decoder: &'a dyn Decoder,
    pub state: &'a mut State,
    pub copies_dir: &'a Path,
    pub now: DateTime<Utc>,
    /// Gives the time since `now`. The runner adds it to `now` for each time that it records.
    /// A test gives a fixed time here, so the speed of the computer does not change its result.
    pub elapsed: &'a dyn Fn() -> Duration,
    pub options: &'a RunOptions,
}

impl std::fmt::Debug for RunInputs<'_> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("RunInputs")
            .field("copies_dir", &self.copies_dir)
            .field("now", &self.now)
            .field("options", &self.options)
            .finish_non_exhaustive()
    }
}

/// Reads the catalog, makes copies, and removes expired copies.
///
/// Use one run at a time for a state and copies folder. Use `available_space` for the production disk check.
/// The report holds the error if a file or SQLite operation stops the run.
pub fn run(
    inputs: RunInputs<'_>,
    index_fetch: impl FnMut(&Url) -> Result<Vec<u8>, GuardError>,
    free_space: impl FnMut(&Path) -> io::Result<u64>,
) -> RunReport {
    let options = inputs.options;
    let reader = IndexReader::new(options.index_base.clone(), index_fetch, options.index_pause)
        .with_pauses(options.index_pause, options.index_retry_pause);
    let mut runner = Runner {
        version_dir: inputs.copies_dir.join("v1"),
        original: options.work_dir.join("original"),
        inputs,
        free_space,
        total_bytes: 0,
        feed_limits: FeedLimits::default(),
        attempted: HashSet::new(),
        stopped_hosts: HashSet::new(),
        report: RunReport::default(),
    };
    if let Err(error) = runner.execute(Catalog::new(reader)) {
        runner.report.error = Some(error);
    }
    runner.report
}

/// Gives the disk space available to the runner.
///
/// # Errors
/// Returns an error if the file system cannot give its available space.
pub fn available_space(path: &Path) -> io::Result<u64> {
    fs4::available_space(path)
}

struct Runner<'a, S> {
    inputs: RunInputs<'a>,
    free_space: S,
    version_dir: PathBuf,
    original: PathBuf,
    total_bytes: u64,
    feed_limits: FeedLimits,
    attempted: HashSet<String>,
    stopped_hosts: HashSet<String>,
    report: RunReport,
}

impl<S: FnMut(&Path) -> io::Result<u64>> Runner<'_, S> {
    fn execute<F: FnMut(&Url) -> Result<Vec<u8>, GuardError>>(
        &mut self,
        mut catalog: Catalog<F>,
    ) -> Result<()> {
        self.prepare()?;
        let feeds = catalog.lists(&mut self.report);
        for (group, feed) in &feeds {
            self.inputs.state.save_feed(
                *group,
                feed,
                self.report.lists_complete,
                self.inputs.keys,
            )?;
        }
        if self.report.lists_complete {
            self.inputs.state.retire_absent(&feeds)?;
        }
        let options = self.inputs.options;
        self.feed_limits.refresh(self.inputs.state.cover_uses()?);
        let feed_covers = self.inputs.state.covers(true)?;
        self.download_step(
            feed_covers.iter().filter(|cover| !cover.done),
            options.new_feed_covers_time,
        )?;
        drop(feed_covers);
        self.read_tracks(&mut catalog, &feeds)?;
        self.feed_limits.refresh(self.inputs.state.cover_uses()?);
        let covers = self.inputs.state.covers(false)?;
        self.download_step(
            covers.iter().filter(|cover| !cover.done && cover.is_track),
            options.new_track_covers_time,
        )?;
        self.download_step(covers.iter().filter(|cover| cover.done), options.check_time)?;
        self.remove_expired()
    }

    fn download_step<'a>(
        &mut self,
        mut covers: impl Iterator<Item = &'a Cover>,
        limit: Duration,
    ) -> Result<()> {
        let started = (self.inputs.elapsed)();
        while let Some(cover) = covers.next() {
            if self.report.disk_limit.is_some() {
                break;
            }
            if (self.inputs.elapsed)().saturating_sub(started) >= limit {
                let now = self.timestamp();
                self.report.skipped_for_time += std::iter::once(cover)
                    .chain(covers)
                    .filter(|cover| self.is_due(cover, now))
                    .count();
                break;
            }
            self.download_if_due(cover)?;
        }
        Ok(())
    }

    fn prepare(&mut self) -> Result<()> {
        let work = &self.inputs.options.work_dir;
        fs::create_dir_all(&self.version_dir)?;
        fs::create_dir_all(work)?;
        let work_path = fs::canonicalize(work)?;
        let copies_path = fs::canonicalize(self.inputs.copies_dir)?;
        ensure!(
            !work_path.starts_with(&copies_path)
                && !copies_path.starts_with(&work_path)
                && !self.inputs.state.path.starts_with(&work_path),
            "The work folder must be separate from the copies and state."
        );
        for entry in fs::read_dir(work)? {
            let entry = entry?;
            if entry.file_type()?.is_dir() {
                fs::remove_dir_all(entry.path())?;
            } else {
                fs::remove_file(entry.path())?;
            }
        }
        self.check_decoders()?;
        self.total_bytes = self.inputs.state.inventory(inventory(&self.version_dir)?)?;
        self.stopped_hosts.extend(
            self.inputs
                .state
                .active_host_waits(self.inputs.now.timestamp())?,
        );
        Ok(())
    }

    fn check_decoders(&self) -> Result<()> {
        for (format, name, bytes) in SELF_TEST_ORIGINALS {
            let path = self.inputs.options.work_dir.join(name);
            let written = fs::write(&path, bytes);
            let outcome = written.and_then(|()| match self.inputs.decoder.decode(&path) {
                DecodeOutcome::Done {
                    original_frames,
                    sides,
                } => Ok(match decoded_copies(&path, original_frames, &sides)? {
                    Some(_) => None,
                    None => Some(MISSING_COPIES.to_owned()),
                }),
                DecodeOutcome::Refused(reason)
                | DecodeOutcome::Unsupported(reason)
                | DecodeOutcome::Stopped(reason) => Ok(Some(reason)),
            });
            let input_removed = remove_file(&path);
            let output_removed = remove_folder(&output_dir(&path));
            if let Some(reason) =
                outcome.with_context(|| format!("The {format} test files could not be used."))?
            {
                bail!("The {format} test decode failed. {reason}");
            }
            input_removed
                .and(output_removed)
                .with_context(|| format!("The {format} test files could not be removed."))?;
        }
        Ok(())
    }

    fn read_tracks<F: FnMut(&Url) -> Result<Vec<u8>, GuardError>>(
        &mut self,
        catalog: &mut Catalog<F>,
        feeds: &[(Group, Feed)],
    ) -> Result<()> {
        if self.report.index_throttled {
            return Ok(());
        }
        for candidate in track_plan(self.inputs.state, feeds, self.inputs.now.timestamp())? {
            let Candidate {
                group, feed, state, ..
            } = candidate;
            let guid = &feed.feed_guid;
            self.report.track_reads += 1;
            match catalog.tracks(group, guid) {
                Ok(tracks) => self.inputs.state.save_tracks(
                    group,
                    guid,
                    tracks,
                    self.timestamp(),
                    self.inputs.keys,
                )?,
                Err(error) => {
                    self.report.index_throttled = error.is_throttled();
                    self.report.issues.push(format!(
                        "The {} track read failed for {guid}. {error}",
                        group.name()
                    ));
                    let retry_at = self.timestamp() + backoff(state.failures, 7);
                    self.inputs.state.track_failure(group, guid, retry_at)?;
                    if self.report.index_throttled {
                        break;
                    }
                }
            }
        }
        Ok(())
    }

    fn timestamp(&self) -> i64 {
        self.inputs
            .now
            .timestamp()
            .saturating_add(duration_seconds((self.inputs.elapsed)()))
    }

    fn is_due(&self, cover: &Cover, now: i64) -> bool {
        let due = match cover.next_try {
            Some(retry) => retry <= now,
            None => {
                !cover.done
                    || cover.remake_due()
                    || cover
                        .last_answer
                        .is_none_or(|last| last < last_check(&cover.key, self.inputs.now))
            }
        };
        due && !self.attempted.contains(&cover.key)
            && !cover
                .host
                .as_ref()
                .is_some_and(|host| self.stopped_hosts.contains(host))
            && !cover
                .validators
                .url
                .as_deref()
                .and_then(host)
                .is_some_and(|host| self.stopped_hosts.contains(&host))
    }

    fn download_if_due(&mut self, cover: &Cover) -> Result<()> {
        if !self.is_due(cover, self.timestamp()) {
            return Ok(());
        }
        let options = self.inputs.options;
        if !self.feed_limits.has_time(&cover.key, options.feed_time) {
            self.report.skipped_for_time += 1;
            return Ok(());
        }
        if cover.bytes == [0; 2]
            && !self.feed_limits.has_space(
                &cover.key,
                options.max_pair_bytes,
                0,
                options.max_feed_bytes,
            )
        {
            self.report.skipped_for_feed_limit += 1;
            return Ok(());
        }
        if !self.can_write(options.max_pair_bytes, 0)? {
            return Ok(());
        }
        self.attempted.insert(cover.key.clone());
        let started = (self.inputs.elapsed)();
        let result = self.download(cover);
        self.feed_limits
            .add_time(&cover.key, (self.inputs.elapsed)().saturating_sub(started));
        let cleanup = remove_file(&self.original).and(remove_folder(&output_dir(&self.original)));
        result.and(cleanup.map_err(Into::into))
    }

    fn download(&mut self, cover: &Cover) -> Result<()> {
        let folder = self.version_dir.join(&cover.key);
        if let Some(values) = self.inputs.state.unsupported(&cover.key)? {
            let (outcome, answered_at) = self.request(&cover.url, Some(&values));
            if outcome == OriginalOutcome::NotModified {
                return self.cover_failure(
                    cover,
                    answered_at,
                    "The original did not change. The decoder does not read its format.".into(),
                    1,
                );
            }
            return self.save_answer(cover, &folder, outcome, answered_at);
        }
        // A cover that is due because of the copy rules gets a request with no condition,
        // because a 304 gives no original to decode (R-COVER-5 item 9).
        let validators = (cover.done && !cover.remake_due() && cover.validators.usable())
            .then_some(&cover.validators);
        let (mut outcome, mut answered_at) = self.request(&cover.url, validators);
        // A 304 is an answer only to a request with a condition. Without one, it is a failure.
        if validators.is_some() && outcome == OriginalOutcome::NotModified {
            if cover.done && copies_present(&folder)? {
                return self.inputs.state.save_copy(
                    &cover.key,
                    cover.bytes,
                    &cover.validators,
                    answered_at,
                    None,
                );
            }
            if !self.can_write(self.inputs.options.max_pair_bytes, 0)? {
                return Ok(());
            }
            self.inputs.state.start_publish(&cover.key)?;
            remove_file(&self.original)?;
            (outcome, answered_at) = self.request(&cover.url, None);
        }
        self.save_answer(cover, &folder, outcome, answered_at)
    }

    /// Records the answer of a request. A 304 is a failure here.
    fn save_answer(
        &mut self,
        cover: &Cover,
        folder: &Path,
        outcome: OriginalOutcome,
        answered_at: i64,
    ) -> Result<()> {
        match outcome {
            OriginalOutcome::Body {
                etag,
                last_modified,
                validator_url,
            } => {
                let values = Validators {
                    etag,
                    last_modified,
                    url: validator_url,
                };
                self.decode(cover, folder, &values, answered_at)
            }
            OriginalOutcome::Throttled { host, retry_after } => {
                let host = host.to_ascii_lowercase();
                self.stopped_hosts.insert(host.clone());
                let retry_at =
                    answered_at.saturating_add(retry_after.map_or(0, retry_after_seconds));
                self.inputs
                    .state
                    .save_host_wait(&cover.key, &host, answered_at, retry_at)
            }
            OriginalOutcome::NotModified => self.cover_failure(
                cover,
                answered_at,
                "The original returned an unexpected HTTP 304.".into(),
                1,
            ),
            OriginalOutcome::Failed(reason) => self.cover_failure(cover, answered_at, reason, 1),
        }
    }

    fn request(&mut self, url: &str, validators: Option<&Validators>) -> (OriginalOutcome, i64) {
        self.report.downloads += 1;
        let result =
            self.inputs
                .originals
                .download(url, validators, &self.original, &self.stopped_hosts);
        let answered_at = self.timestamp();
        thread::sleep(self.inputs.options.original_pause);
        (result, answered_at)
    }

    fn decode(
        &mut self,
        cover: &Cover,
        folder: &Path,
        values: &Validators,
        answered_at: i64,
    ) -> Result<()> {
        let now = self.timestamp();
        self.inputs
            .state
            .start_decode(&cover.key, now, now + 30 * DAY)?;
        match self.inputs.decoder.decode(&self.original) {
            DecodeOutcome::Done {
                original_frames,
                sides,
            } => {
                let result = match decoded_copies(&self.original, original_frames, &sides) {
                    Ok(Some((frames, bytes))) => {
                        self.publish(cover, folder, values, answered_at, &frames, bytes)
                    }
                    // A faulty decode process must not stop the run for the other covers.
                    Ok(None) => {
                        return self.cover_failure(cover, answered_at, MISSING_COPIES.into(), 30);
                    }
                    Err(error) => Err(error.into()),
                };
                if result.is_err() {
                    // The decode did not stop, so the 30-day wait of a stopped decode does not
                    // apply (ADR 0161 R-COVER-6 item 4). The next run tries again.
                    self.inputs.state.defer_publish(&cover.key, now)?;
                }
                result
            }
            DecodeOutcome::Refused(reason) => self.cover_failure(cover, answered_at, reason, 1),
            DecodeOutcome::Unsupported(reason) => {
                self.inputs.state.save_unsupported(&cover.key, values)?;
                self.cover_failure(cover, answered_at, reason, 1)
            }
            DecodeOutcome::Stopped(reason) => self.cover_failure(cover, answered_at, reason, 30),
        }
    }

    fn cover_failure(
        &mut self,
        cover: &Cover,
        answered_at: i64,
        reason: String,
        min_days: i64,
    ) -> Result<()> {
        self.report
            .issues
            .push(format!("Cover {} failed. {reason}", cover.key));
        let delay = backoff(cover.failures, 30).max(min_days * DAY);
        self.inputs
            .state
            .cover_failure(&cover.key, answered_at, self.timestamp() + delay)
    }

    fn publish(
        &mut self,
        cover: &Cover,
        folder: &Path,
        values: &Validators,
        answered_at: i64,
        frames: &Frames,
        bytes: [u64; 2],
    ) -> Result<()> {
        let decoded = output_dir(&self.original);
        let size = bytes[0].saturating_add(bytes[1]);
        let earlier = cover.bytes[0].saturating_add(cover.bytes[1]);
        if !self.can_write(size, earlier)? {
            return self.defer_publish(cover, DAY);
        }
        if !self.feed_limits.has_space(
            &cover.key,
            size,
            earlier,
            self.inputs.options.max_feed_bytes,
        ) {
            self.report.skipped_for_feed_limit += 1;
            return self.defer_publish(cover, WEEK);
        }
        fs::create_dir_all(folder)?;
        let mut published_sizes = cover.bytes;
        for (index, name) in COPY_NAMES.iter().enumerate() {
            let size = bytes[index];
            if !self.can_write(size, 0)? {
                return self.defer_publish(cover, DAY);
            }
            if index == 0 {
                self.inputs.state.start_publish(&cover.key)?;
            }
            let mut input = File::open(decoded.join(name))?;
            write_atomic(folder, name, |file| io::copy(&mut input, file).map(|_| ()))
                .with_context(|| format!("The runner could not publish cover {}.", cover.key))?;
            self.total_bytes = self
                .total_bytes
                .saturating_sub(cover.bytes[index])
                .saturating_add(size);
            self.feed_limits
                .replace_bytes(&cover.key, cover.bytes[index], size);
            published_sizes[index] = size;
            self.inputs.state.save_sizes(&cover.key, published_sizes)?;
        }
        self.inputs
            .state
            .save_copy(&cover.key, bytes, values, answered_at, Some(frames))?;
        self.report.published += 1;
        Ok(())
    }

    fn defer_publish(&self, cover: &Cover, delay: i64) -> Result<()> {
        self.inputs
            .state
            .defer_publish(&cover.key, self.timestamp().saturating_add(delay))
    }

    fn can_write(&mut self, size: u64, earlier: u64) -> Result<bool> {
        let used = self.total_bytes.saturating_sub(earlier);
        let total_limit = self.inputs.options.max_copy_bytes;
        let limit = if used >= total_limit || size > total_limit - used {
            Some(DiskLimit::CopyBytes)
        } else if (self.free_space)(&self.version_dir)?
            .checked_sub(size)
            .is_none_or(|free| free < self.inputs.options.min_free_bytes)
        {
            Some(DiskLimit::FreeSpace)
        } else {
            None
        };
        if let Some(limit) = limit {
            if self.report.disk_limit.is_none() {
                self.report.disk_limit = Some(limit);
                match limit {
                    DiskLimit::CopyBytes => {
                        eprintln!("The cover copy limit stopped downloads or publication.")
                    }
                    DiskLimit::FreeSpace => {
                        eprintln!("The disk space reserve stopped downloads or publication.")
                    }
                }
            }
            return Ok(false);
        }
        Ok(true)
    }

    fn remove_expired(&mut self) -> Result<()> {
        if !self.report.lists_complete {
            return Ok(());
        }
        self.inputs
            .state
            .count_unused(self.inputs.now.timestamp().div_euclid(DAY))?;
        for key in self.inputs.state.expired()? {
            let folder = self.version_dir.join(&key);
            // The row goes first. When a file removal then fails, the next run finds the copy
            // on disk as a copy with no known user (ADR 0161 R-COVER-9 item 4).
            self.inputs.state.forget_cover(&key)?;
            self.report.removed += 1;
            match fs::symlink_metadata(&folder) {
                Ok(info) if info.is_dir() => {}
                // A link can point to the folder of a key that has a user. Remove only the link.
                Ok(_) => {
                    remove_file(&folder)?;
                    continue;
                }
                Err(error) if error.kind() == ErrorKind::NotFound => continue,
                Err(error) => return Err(error.into()),
            }
            for name in COPY_NAMES {
                remove_file(&folder.join(name))?;
            }
            match fs::remove_dir(&folder) {
                Err(error)
                    if matches!(
                        error.kind(),
                        ErrorKind::NotFound | ErrorKind::DirectoryNotEmpty
                    ) => {}
                result => result?,
            }
        }
        Ok(())
    }
}

struct Candidate<'a> {
    group: Group,
    feed: &'a Feed,
    state: TrackState,
    priority: u8,
    due: Option<i64>,
}

fn track_plan<'a>(
    state: &State,
    feeds: &'a [(Group, Feed)],
    now: i64,
) -> Result<Vec<Candidate<'a>>> {
    let mut candidates = Vec::new();
    for (group, feed) in feeds {
        if feed.episode_count == Some(0) {
            continue;
        }
        let track = state.track_state(*group, &feed.feed_guid)?;
        if track.next_try.is_some_and(|retry| retry > now) {
            continue;
        }
        let due = track
            .last_read
            .map(|last| last + catalog::interval(*group, &feed.feed_guid).num_seconds())
            .filter(|&time| time <= now);
        let priority = match track.last_read {
            None => 0,
            Some(_) if track.updated_at != Some(feed.updated_at) => 1,
            Some(_) if due.is_some() => 2,
            Some(_) => continue,
        };
        candidates.push(Candidate {
            group: *group,
            feed,
            state: track,
            priority,
            due,
        });
    }
    candidates.sort_by_key(|entry| (entry.priority, entry.due));
    let mut due: Vec<_> = candidates
        .iter()
        .enumerate()
        .filter_map(|(index, candidate)| candidate.due.map(|time| (time, index)))
        .collect();
    due.sort_unstable();
    let reserved: HashSet<_> = due
        .into_iter()
        .take(TRACK_RESERVE)
        .map(|(_, index)| index)
        .collect();
    let mut available = TRACK_LIMIT - reserved.len();
    Ok(candidates
        .into_iter()
        .enumerate()
        .filter_map(|(index, candidate)| {
            if reserved.contains(&index) {
                Some(candidate)
            } else if available > 0 {
                available -= 1;
                Some(candidate)
            } else {
                None
            }
        })
        .collect())
}

/// Gives the frame values of a decode for the state (R-COVER-5 item 9 sub-item 1).
/// Gives the frames and the sizes of the copies in `output_dir(original)`.
///
/// Gives `None` when the report or the folder does not have both copies. The decode process reads
/// data from unknown hosts, so its report can be false.
fn decoded_copies(
    original: &Path,
    original_frames: u32,
    sides: &[SideResult],
) -> io::Result<Option<(Frames, [u64; 2])>> {
    let mut copies = [0; 2];
    for (frames, side) in copies.iter_mut().zip(SIDES) {
        let Some(result) = sides.iter().find(|result| result.side == side) else {
            return Ok(None);
        };
        *frames = result.frames;
    }
    let bytes = copy_sizes(&output_dir(original))?;
    if bytes.contains(&0) {
        return Ok(None);
    }
    let frames = Frames {
        original: original_frames,
        copies,
        rules: COPY_RULES,
    };
    Ok(Some((frames, bytes)))
}

fn backoff(failures: u32, max_days: i64) -> i64 {
    (1_i64 << failures.min(5)).min(max_days) * DAY
}

fn duration_seconds(duration: Duration) -> i64 {
    i64::try_from(duration.as_secs()).unwrap_or(i64::MAX)
}

fn retry_after_seconds(duration: Duration) -> i64 {
    duration_seconds(duration).saturating_add(i64::from(duration.subsec_nanos() > 0))
}

fn last_check(key: &str, now: DateTime<Utc>) -> i64 {
    let hour = i64::from(
        u32::from_str_radix(&key[..8], 16).expect("The state holds a valid cover key.") % 168,
    );
    let now = now.timestamp();
    // January 1, 1970 was a Thursday.
    let monday = now - (now + 3 * DAY).rem_euclid(WEEK);
    let check = monday + hour * HOUR;
    if check > now { check - WEEK } else { check }
}

fn inventory(version_dir: &Path) -> Result<HashMap<String, [u64; 2]>> {
    let mut inventory = HashMap::new();
    for entry in fs::read_dir(version_dir)? {
        let entry = entry?;
        let Some(key) = entry
            .file_name()
            .into_string()
            .ok()
            .filter(|key| valid_key(key))
        else {
            continue;
        };
        if entry.file_type()?.is_dir() {
            let folder = entry.path();
            for name in COPY_NAMES {
                remove_file(&folder.join(format!("{name}.tmp")))?;
            }
            let bytes = copy_sizes(&folder)?;
            if bytes != [0, 0] {
                inventory.insert(key, bytes);
            }
        }
    }
    Ok(inventory)
}

fn copy_sizes(folder: &Path) -> io::Result<[u64; 2]> {
    let mut bytes = [0; 2];
    for (index, name) in COPY_NAMES.iter().enumerate() {
        match fs::symlink_metadata(folder.join(name)) {
            Ok(info) if info.is_file() => bytes[index] = info.len(),
            Ok(_) => {
                return Err(io::Error::other(
                    "The copy path must identify a regular file.",
                ));
            }
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    Ok(bytes)
}

fn copies_present(folder: &Path) -> io::Result<bool> {
    Ok(copy_sizes(folder)?.iter().all(|&size| size > 0))
}

fn remove_file(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

fn remove_folder(path: &Path) -> io::Result<()> {
    match fs::remove_dir_all(path) {
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fakes;

    impl CoverKeys for Fakes {
        fn key(&self, cover_url: &str) -> String {
            let number: u32 = cover_url.rsplit('/').next().unwrap().parse().unwrap();
            format!("{number:032x}")
        }
    }

    impl Originals for Fakes {
        fn download(
            &mut self,
            _: &str,
            _: Option<&Validators>,
            target: &Path,
            _: &HashSet<String>,
        ) -> OriginalOutcome {
            fs::write(target, b"original").unwrap();
            OriginalOutcome::Body {
                etag: None,
                last_modified: None,
                validator_url: None,
            }
        }
    }

    impl Decoder for Fakes {
        fn decode(&self, original: &Path) -> DecodeOutcome {
            let out = output_dir(original);
            fs::create_dir(&out).unwrap();
            let sides = SIDES
                .iter()
                .zip(COPY_NAMES)
                .map(|(&side, name)| {
                    fs::write(out.join(name), b"copy").unwrap();
                    SideResult {
                        side,
                        kind: crate::Kind::Still,
                        frames: 1,
                        bytes: 4,
                    }
                })
                .collect();
            DecodeOutcome::Done {
                original_frames: 1,
                sides,
            }
        }
    }

    #[test]
    fn a_full_state_file_stops_the_run_and_the_copies_stay() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("target/test-tmp");
        fs::create_dir_all(&root).unwrap();
        let dir = tempfile::tempdir_in(root).unwrap();
        let copies_dir = dir.path().join("art");
        let mut state = State::open(&dir.path().join("test.sqlite")).unwrap();
        let options = RunOptions {
            work_dir: dir.path().join("work"),
            index_pause: Duration::ZERO,
            original_pause: Duration::ZERO,
            ..RunOptions::default()
        };
        let run_with = |state: &mut State, feeds: u32| {
            let inputs = RunInputs {
                keys: &Fakes,
                originals: &mut Fakes,
                decoder: &Fakes,
                state,
                copies_dir: &copies_dir,
                now: "2026-12-21T00:00:00Z".parse().unwrap(),
                elapsed: &|| Duration::ZERO,
                options: &options,
            };
            let index = |url: &Url| {
                let count = if url.path().starts_with("/v1") {
                    feeds
                } else {
                    0
                };
                let data: Vec<_> = (0..count)
                    .map(|n| {
                        serde_json::json!({
                            "feed_guid": format!("feed-{n}"),
                            "updated_at": 1,
                            "episode_count": 0,
                            "image_url": format!("https://one.example/{n}"),
                        })
                    })
                    .collect();
                let page = serde_json::json!({"data": data, "pagination": {"has_more": false}});
                Ok(serde_json::to_vec(&page).unwrap())
            };
            run(inputs, index, |_| Ok(u64::MAX))
        };
        let report = run_with(&mut state, 1);
        assert!(report.error.is_none(), "{report:?}");
        assert_eq!(report.published, 1);

        let pages: u32 = state
            .db
            .pragma_query_value(None, "page_count", |row| row.get(0))
            .unwrap();
        state
            .db
            .pragma_update_and_check(None, "max_page_count", pages, |_| Ok(()))
            .unwrap();
        let report = run_with(&mut state, 2_000);
        let error = report.error.expect("the state cannot grow");
        assert_eq!(
            error
                .downcast_ref::<rusqlite::Error>()
                .and_then(rusqlite::Error::sqlite_error_code),
            Some(rusqlite::ErrorCode::DiskFull),
            "{error:?}"
        );
        for name in COPY_NAMES {
            let copy = copies_dir.join("v1").join(format!("{:032x}", 0)).join(name);
            assert_eq!(fs::read(copy).unwrap(), b"copy");
        }
    }
}
