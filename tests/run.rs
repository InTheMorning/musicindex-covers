use std::{
    cell::Cell,
    collections::{HashMap, HashSet, VecDeque},
    fs,
    path::{Path, PathBuf},
    rc::Rc,
    time::{Duration, Instant},
};

use chrono::{DateTime, TimeDelta, Utc};
use musicindex_covers::{
    COPY_RULES, CoverKeys, DecodeOutcome, Decoder, DiskLimit, Kind, OriginalOutcome, Originals,
    RunInputs, RunOptions, RunReport, SIDES, SideResult, State, Validators, output_dir, run,
};
use musicindex_fetch_guard::GuardError;
use rusqlite::Connection;
use serde_json::{Value, json};
use tempfile::TempDir;
use url::Url;

const A: &str = "https://one.example/cover";
const B: &str = "https://one.example/other";
const C: &str = "https://two.example/cover";
const DAY: i64 = 86_400;

#[derive(Default)]
struct Keys(HashMap<&'static str, u32>);

impl CoverKeys for Keys {
    fn key(&self, cover_url: &str) -> String {
        let prefix = self
            .0
            .get(cover_url)
            .copied()
            .unwrap_or_else(|| match cover_url {
                A => 0,
                B => 1,
                C => 2,
                _ => panic!("The test URL has no key."),
            });
        format!("{prefix:08x}{prefix:024x}")
    }
}

#[derive(Default)]
struct Downloads {
    calls: Vec<(String, Option<Validators>)>,
    answers: VecDeque<OriginalOutcome>,
    clock: Rc<Cell<Duration>>,
    duration: Duration,
}

impl Originals for Downloads {
    fn download(
        &mut self,
        url: &str,
        validators: Option<&Validators>,
        file: &Path,
        stopped: &HashSet<String>,
    ) -> OriginalOutcome {
        assert!(!stopped.contains(Url::parse(url).unwrap().host_str().unwrap()));
        self.calls.push((url.into(), validators.cloned()));
        self.clock.set(self.clock.get() + self.duration);
        let answer = self.answers.pop_front().unwrap_or_else(|| body("new", url));
        if matches!(answer, OriginalOutcome::Body { .. }) {
            fs::write(file, b"original").unwrap();
        }
        answer
    }
}

/// A decoder that writes two copies. `frames` gives the frame count of the original and of
/// the two copies, in the order of `SIDES`.
struct Decode {
    outcome: Option<DecodeOutcome>,
    fail_self_test: bool,
    frames: (u32, [u32; 2]),
    copies: [&'static [u8]; 2],
    clock: Rc<Cell<Duration>>,
    duration: Duration,
}

impl Decoder for Decode {
    fn decode(&self, original: &Path) -> DecodeOutcome {
        if original.file_name().unwrap() == "original" {
            self.clock.set(self.clock.get() + self.duration);
            if let Some(outcome) = &self.outcome {
                return outcome.clone();
            }
        } else if self.fail_self_test && original.extension().unwrap() == "jpg" {
            return DecodeOutcome::Stopped("The decoder stopped.".into());
        }
        assert!(original.is_file());
        let out = output_dir(original);
        fs::create_dir(&out).unwrap();
        fs::write(out.join("192.webp"), self.copies[0]).unwrap();
        fs::write(out.join("512.webp"), self.copies[1]).unwrap();
        let sides = SIDES
            .iter()
            .zip(self.frames.1)
            .zip(self.copies)
            .map(|((&side, frames), copy)| SideResult {
                side,
                kind: if frames == 1 {
                    Kind::Still
                } else {
                    Kind::Animated
                },
                frames,
                bytes: copy.len() as u64,
            })
            .collect();
        DecodeOutcome::Done {
            original_frames: self.frames.0,
            sides,
        }
    }
}

struct Fixture {
    _dir: TempDir,
    db_file: PathBuf,
    out: PathBuf,
    state: State,
    options: RunOptions,
    keys: Keys,
    downloads: Downloads,
    decode: Decode,
    clock: Rc<Cell<Duration>>,
}

impl Fixture {
    fn new() -> Self {
        let temp = Path::new(env!("CARGO_TARGET_TMPDIR"));
        fs::create_dir_all(temp).unwrap();
        let dir = tempfile::tempdir_in(temp).unwrap();
        let db_file = dir.path().join("test.sqlite");
        let mut options = RunOptions::new(Url::parse("https://index.example").unwrap());
        options.work_dir = dir.path().join("work");
        options.index_pause = Duration::ZERO;
        options.index_retry_pause = Duration::ZERO;
        options.original_pause = Duration::ZERO;
        let clock = Rc::new(Cell::new(Duration::ZERO));
        Self {
            db_file: db_file.clone(),
            out: dir.path().join("art"),
            state: State::open(&db_file).unwrap(),
            options,
            keys: Keys::default(),
            downloads: Downloads {
                clock: Rc::clone(&clock),
                ..Downloads::default()
            },
            decode: Decode {
                outcome: None,
                fail_self_test: false,
                frames: (1, [1, 1]),
                copies: [b"small", b"large"],
                clock: Rc::clone(&clock),
                duration: Duration::ZERO,
            },
            clock,
            _dir: dir,
        }
    }

    fn run(&mut self, now: DateTime<Utc>, index: impl FnMut(&Url) -> Reply) -> RunReport {
        self.run_with_disk(now, index, |_| Ok(u64::MAX))
    }

    fn run_with_disk(
        &mut self,
        now: DateTime<Utc>,
        mut index: impl FnMut(&Url) -> Reply,
        free: impl FnMut(&Path) -> std::io::Result<u64>,
    ) -> RunReport {
        self.clock.set(Duration::ZERO);
        run(
            RunInputs {
                keys: &self.keys,
                originals: &mut self.downloads,
                decoder: &self.decode,
                state: &mut self.state,
                copies_dir: &self.out,
                now,
                elapsed: &|| self.clock.get(),
                options: &self.options,
            },
            |url| index(url).map(|value| serde_json::to_vec(&value).unwrap()),
            free,
        )
    }

    fn db(&self) -> Connection {
        Connection::open(&self.db_file).unwrap()
    }

    fn copies(&self, url: &str) -> PathBuf {
        self.out.join("v1").join(self.keys.key(url))
    }
}

type Reply = Result<Value, GuardError>;

fn monday() -> DateTime<Utc> {
    "2026-12-21T00:00:00Z".parse().unwrap()
}

fn body(etag: &str, url: &str) -> OriginalOutcome {
    OriginalOutcome::Body {
        etag: Some(etag.into()),
        last_modified: Some("date".into()),
        validator_url: Some(url.into()),
    }
}

fn feed(guid: &str, updated: i64, count: i64, image: Option<&str>) -> Value {
    json!({"feed_guid": guid, "updated_at": updated, "episode_count": count, "image_url": image})
}

fn page(data: impl Into<Value>, next: Option<&str>) -> Value {
    json!({"data": data.into(), "pagination": {"has_more": next.is_some(), "cursor": next}})
}

fn track_page(updated: i64, tracks: Vec<Value>, next: Option<&str>) -> Value {
    page(
        json!({"updated_at": updated, "episode_count": 2, "tracks": tracks}),
        next,
    )
}

fn list(url: &Url, music: Vec<Value>) -> Reply {
    match url.path() {
        "/v1/feeds/recent" => Ok(page(music, None)),
        "/podcast/v1/feeds/recent" => Ok(page(Vec::<Value>::new(), None)),
        _ => panic!("Unexpected index request {url}."),
    }
}

fn assert_good(report: &RunReport) {
    assert!(report.error.is_none(), "{report:?}");
}

#[test]
fn track_budget_reserves_two_hundred_reads_and_paginates_lists() {
    let mut fixture = Fixture::new();
    let old: Vec<_> = (0..220)
        .map(|n| feed(&format!("old-{n}"), 1, 2, None))
        .collect();
    let recent: Vec<_> = (0..1_040)
        .map(|n| feed(&format!("new-{n}"), 2, 2, None))
        .collect();
    let index = |url: &Url, add_new: bool| {
        if url.path() == "/v1/feeds/recent" {
            assert!(
                url.query_pairs()
                    .any(|(name, value)| name == "limit" && value == "200")
            );
            let offset = url
                .query_pairs()
                .find(|(name, _)| name == "cursor")
                .map_or(0, |(_, value)| value.parse::<usize>().unwrap());
            let rows: Vec<_> = recent
                .iter()
                .take(if add_new { recent.len() } else { 0 })
                .chain(old.iter())
                .skip(offset)
                .take(200)
                .cloned()
                .collect();
            let end = offset + rows.len();
            let cursor =
                (end < old.len() + if add_new { recent.len() } else { 0 }).then(|| end.to_string());
            Ok(page(rows, cursor.as_deref()))
        } else if url.path().contains("recent") {
            list(url, Vec::new())
        } else {
            Ok(track_page(
                if url.path().contains("old-") { 1 } else { 2 },
                vec![],
                None,
            ))
        }
    };
    let first = fixture.run(monday(), |url| index(url, false));
    assert_good(&first);
    assert_eq!(first.track_reads, 220);
    let mut old_reads = 0;
    let mut new_reads = 0;
    let second = fixture.run(monday() + TimeDelta::days(31), |url| {
        old_reads += usize::from(url.path().contains("old-"));
        new_reads += usize::from(url.path().contains("new-"));
        if url.path().contains("new-") {
            assert_eq!(old_reads, 0);
        }
        index(url, true)
    });
    assert_good(&second);
    assert_eq!((second.track_reads, old_reads, new_reads), (1000, 200, 800));
}

#[test]
fn index_429_stops_the_index_and_preserves_cover_work() {
    let mut fixture = Fixture::new();
    let mut paths = Vec::new();
    let report = fixture.run(monday(), |url| {
        paths.push(url.path().to_owned());
        match url.path() {
            "/v1/feeds/recent" => Ok(page(vec![feed("one", 1, 2, Some(A))], Some("next"))),
            _ => unreachable!(),
        }
        .and_then(|answer| {
            if url.query_pairs().any(|(name, _)| name == "cursor") {
                Err(GuardError::Status(429))
            } else {
                Ok(answer)
            }
        })
    });
    assert_good(&report);
    assert!(report.index_throttled);
    assert!(!report.lists_complete);
    assert_eq!(paths, ["/v1/feeds/recent"; 2]);
    assert!(fixture.copies(A).join("192.webp").exists());

    let mut tracks = Vec::new();
    let report = fixture.run(monday(), |url| match url.path() {
        path if path.ends_with("/recent") => list(
            url,
            vec![feed("two", 2, 2, None), feed("one", 1, 2, Some(A))],
        ),
        path => {
            tracks.push(path.to_owned());
            Err(GuardError::Status(429))
        }
    });
    assert_good(&report);
    assert!(report.lists_complete && report.index_throttled);
    assert_eq!(tracks, ["/v1/feeds/two"]);
}

#[test]
fn failed_track_read_retries_after_one_two_four_and_seven_days() {
    let mut fixture = Fixture::new();
    for (day, expected_reads, expected_retry) in [
        (0, 1, 1),
        (0, 0, 1),
        (1, 1, 3),
        (2, 0, 3),
        (3, 1, 7),
        (7, 1, 14),
        (13, 0, 14),
        (14, 1, 21),
    ] {
        let report = fixture.run(monday() + TimeDelta::days(day), |url| match url.path() {
            "/v1/feeds/one" => Err(GuardError::Status(404)),
            _ => list(url, vec![feed("one", 1, 1, None)]),
        });
        assert_good(&report);
        assert_eq!(report.track_reads, expected_reads);
        let row = fixture
            .db()
            .query_row("SELECT updated_at, next_try FROM feeds", [], |row| {
                Ok((row.get::<_, Option<i64>>(0)?, row.get::<_, i64>(1)?))
            })
            .unwrap();
        assert_eq!(row, (None, monday().timestamp() + expected_retry * DAY));
    }
}

#[test]
fn track_pages_commit_together_and_keep_groups_and_sources() {
    let mut fixture = Fixture::new();
    let index = |url: &Url, updated, fail_second| match url.path() {
        "/v1/feeds/recent" => list(url, vec![feed("shared", updated, 2, None)]),
        "/podcast/v1/feeds/recent" => Ok(page(vec![feed("shared", 1, 0, Some(C))], None)),
        "/v1/feeds/shared" if url.query_pairs().any(|(name, _)| name == "cursor") => {
            if fail_second {
                Err(GuardError::Status(500))
            } else {
                Ok(track_page(updated, vec![json!({"image_url": C})], None))
            }
        }
        "/v1/feeds/shared" => Ok(track_page(
            updated,
            vec![json!({"track_image_url": (updated == 1).then_some(A), "image_url": B})],
            Some("p2"),
        )),
        _ => panic!("Unexpected index request {url}."),
    };
    let start = fixture.run(monday(), |url| index(url, 1, false));
    assert_good(&start);
    assert_eq!((start.track_reads, start.published), (1, 3));
    let fail = fixture.run(monday() + TimeDelta::days(1), |url| index(url, 2, true));
    assert_good(&fail);
    let late = fixture.run(monday() + TimeDelta::hours(25), |url| index(url, 2, false));
    assert_good(&late);
    assert_eq!(late.track_reads, 0);
    let db = fixture.db();
    assert_eq!(
        db.query_row("SELECT count(*) FROM uses", [], |row| row.get::<_, i64>(0))
            .unwrap(),
        4
    );
    assert_eq!(
        db.query_row(
            "SELECT updated_at FROM feeds WHERE feed_group = 'music'",
            [],
            |row| row.get::<_, i64>(0)
        )
        .unwrap(),
        1
    );
    assert!(fixture.copies(A).join("512.webp").exists());
    // The second track page gives C as a track cover of the music feed.
    assert_eq!(
        db.query_row(
            "SELECT count(*) FROM uses WHERE feed_group = 'music' AND source = 'track' AND url = ?",
            [C],
            |row| row.get::<_, i64>(0)
        )
        .unwrap(),
        1
    );
    assert_good(&fixture.run(monday() + TimeDelta::days(2), |url| index(url, 2, false)));
    assert_eq!(
        db.query_row("SELECT count(*) FROM uses", [], |row| row.get::<_, i64>(0))
            .unwrap(),
        3
    );
}

#[test]
fn weekly_check_uses_key_hour_and_repeats_a_304_for_a_missing_copy() {
    let mut fixture = Fixture::new();
    fixture.keys.0.insert(A, 170);
    let index = |url: &Url| list(url, vec![feed("one", 1, 0, Some(A))]);
    assert_good(&fixture.run(monday(), index));
    assert_eq!(fixture.downloads.calls, [(A.into(), None)]);
    assert_good(&fixture.run(monday() + TimeDelta::hours(1), index));
    assert_eq!(fixture.downloads.calls.len(), 1);

    fs::remove_file(fixture.copies(A).join("512.webp")).unwrap();
    fixture.downloads.answers = [OriginalOutcome::NotModified, body("fresh", A)].into();
    assert_good(&fixture.run(monday() + TimeDelta::hours(2), index));
    assert_eq!(
        fixture.downloads.calls[1].1,
        Some(Validators {
            etag: Some("new".into()),
            last_modified: Some("date".into()),
            url: Some(A.into())
        })
    );
    assert_eq!(fixture.downloads.calls[2], (A.into(), None));
    assert!(fixture.copies(A).join("512.webp").exists());
    assert_good(&fixture.run(monday() + TimeDelta::days(7) + TimeDelta::hours(1), index));
    assert_eq!(fixture.downloads.calls.len(), 3);
    fixture.downloads.answers = [OriginalOutcome::NotModified].into();
    assert_good(&fixture.run(monday() + TimeDelta::days(7) + TimeDelta::hours(2), index));
    assert_eq!(
        fixture.downloads.calls[3]
            .1
            .as_ref()
            .unwrap()
            .etag
            .as_deref(),
        Some("fresh")
    );
    assert_eq!(fixture.downloads.calls.len(), 4);
}

#[test]
fn throttle_stops_one_host_and_obeys_its_long_retry_after() {
    let mut fixture = Fixture::new();
    fixture.keys.0.insert(C, 100);
    let index = |url: &Url| {
        list(
            url,
            vec![
                feed("one", 3, 0, Some(A)),
                feed("two", 2, 0, Some(B)),
                feed("three", 1, 0, Some(C)),
            ],
        )
    };
    fixture
        .downloads
        .answers
        .push_back(OriginalOutcome::Throttled {
            host: "one.example".into(),
            retry_after: Some(Duration::from_secs(3 * DAY as u64)),
        });
    assert_good(&fixture.run(monday(), index));
    assert_eq!(
        fixture.downloads.calls,
        [(A.into(), None), (C.into(), None)]
    );
    assert_good(&fixture.run(monday() + TimeDelta::days(2), index));
    assert_eq!(fixture.downloads.calls.len(), 2);
    assert_good(&fixture.run(monday() + TimeDelta::days(3), index));
    assert_eq!(
        &fixture.downloads.calls[2..],
        &[(A.into(), None), (B.into(), None)]
    );
}

#[test]
fn interrupted_publication_reuses_no_validators_and_cleans_temporary_files() {
    let mut fixture = Fixture::new();
    let index = |url: &Url| list(url, vec![feed("one", 1, 0, Some(A))]);
    assert_good(&fixture.run(monday() - TimeDelta::days(1), index));
    let db = fixture.db();
    db.execute_batch(
        "CREATE TRIGGER interrupt BEFORE UPDATE OF done ON covers
        WHEN NEW.done = 1 BEGIN SELECT RAISE(FAIL, 'test interruption'); END;",
    )
    .unwrap();
    // Other bytes in the published copies show that the interrupted run renamed both files.
    fs::write(fixture.copies(A).join("192.webp"), b"x").unwrap();
    fs::write(fixture.copies(A).join("512.webp"), b"x").unwrap();
    fixture.downloads.answers.push_back(body("lost", A));
    let report = fixture.run(monday(), index);
    assert_eq!(
        fs::read(fixture.copies(A).join("192.webp")).unwrap(),
        b"small"
    );
    assert_eq!(
        fs::read(fixture.copies(A).join("512.webp")).unwrap(),
        b"large"
    );
    assert!(report.error.is_some());
    assert!(fixture.downloads.calls[1].1.is_some());
    let row = db
        .query_row(
            "SELECT done, etag, bytes_192, bytes_512, decode_attempt FROM covers",
            [],
            |row| {
                Ok((
                    row.get::<_, bool>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, i64>(3)?,
                    row.get::<_, i64>(4)?,
                ))
            },
        )
        .unwrap();
    assert_eq!(row, (false, "new".into(), 5, 5, monday().timestamp()));
    db.execute_batch("DROP TRIGGER interrupt").unwrap();
    // The run writes no copy of B, so only the start of the run can remove this file.
    let temporary_copy = fixture.copies(B).join("192.webp.tmp");
    fs::create_dir_all(fixture.copies(B)).unwrap();
    fs::write(&temporary_copy, b"old temp").unwrap();
    fs::write(fixture.options.work_dir.join("old"), b"old original").unwrap();
    fixture.state = State::open(&fixture.db_file).unwrap();
    assert_good(&fixture.run(monday(), index));
    assert_eq!(fixture.downloads.calls[2], (A.into(), None));
    assert!(!temporary_copy.exists());
    assert_eq!(fs::read_dir(&fixture.options.work_dir).unwrap().count(), 0);
}

#[test]
fn disk_limits_prevent_publication_and_still_allow_removal() {
    let mut fixture = Fixture::new();
    fixture.options.max_pair_bytes = 10;
    let index = |url: &Url| list(url, vec![feed("one", 1, 0, Some(A))]);
    fixture.options.max_copy_bytes = 0;
    let report = fixture.run(monday(), index);
    assert_good(&report);
    assert_eq!(report.disk_limit, Some(DiskLimit::CopyBytes));
    assert!(!fixture.copies(A).join("192.webp").exists());
    assert_eq!(report.downloads, 0);
    assert_eq!(fixture.run(monday(), index).downloads, 0);

    fixture.options.max_copy_bytes = 10;
    fixture.options.min_free_bytes = 50;
    let report = fixture.run_with_disk(monday(), index, |_| Ok(59));
    assert_good(&report);
    assert_eq!(report.disk_limit, Some(DiskLimit::FreeSpace));
    assert_eq!(report.published, 0);
    assert_eq!(report.downloads, 0);
    assert_eq!(
        fixture.run_with_disk(monday(), index, |_| Ok(59)).downloads,
        0
    );
    assert!(fixture.downloads.calls.is_empty());
    let mut checks = 0;
    let report = fixture.run_with_disk(monday(), index, |_| {
        checks += 1;
        Ok(100)
    });
    assert_good(&report);
    assert_eq!((report.published, checks), (1, 4));

    let next_week = monday() + TimeDelta::weeks(1);
    let report = fixture.run(next_week, index);
    assert_good(&report);
    assert_eq!(report.disk_limit, Some(DiskLimit::CopyBytes));
    assert_eq!(report.downloads, 0);

    fixture
        .db()
        .execute("UPDATE covers SET unused_days = 29", [])
        .unwrap();
    let index = |url: &Url| list(url, vec![feed("two", 1, 0, Some(B))]);
    let report = fixture.run(next_week + TimeDelta::days(1), index);
    assert_good(&report);
    assert_eq!(report.disk_limit, Some(DiskLimit::CopyBytes));
    assert_eq!(report.removed, 1);
    assert!(!fixture.copies(A).exists());
}

fn tracks(images: &[&str]) -> Reply {
    let tracks = images
        .iter()
        .map(|image| json!({"track_image_url": image}))
        .collect();
    Ok(track_page(1, tracks, None))
}

fn feed_bytes(fixture: &Fixture, guid: &str) -> i64 {
    fixture
        .db()
        .query_row(
            "SELECT sum(bytes_192 + bytes_512) FROM covers
             WHERE url IN (SELECT url FROM uses WHERE feed_group = 'music' AND guid = ?)",
            [guid],
            |row| row.get(0),
        )
        .unwrap()
}

#[test]
fn a_newer_feed_cannot_use_the_disk_allowance_of_another_feed() {
    let mut fixture = Fixture::new();
    fixture.options.max_pair_bytes = 10;
    fixture.options.max_feed_bytes = 10;
    let report = fixture.run(monday(), |url| match url.path() {
        "/v1/feeds/one" => tracks(&[A, B]),
        "/v1/feeds/two" => tracks(&[C]),
        _ => list(url, vec![feed("one", 2, 2, None), feed("two", 1, 1, None)]),
    });
    assert_good(&report);
    assert_eq!(report.skipped_for_feed_limit, 1);
    assert_eq!(
        fixture.downloads.calls,
        [(A.into(), None), (C.into(), None)]
    );
    assert_eq!(feed_bytes(&fixture, "one"), 10);
    assert!(fixture.copies(C).join("512.webp").is_file());
}

#[test]
fn a_shared_cover_can_use_the_disk_allowance_of_either_feed() {
    let mut fixture = Fixture::new();
    fixture.options.max_pair_bytes = 10;
    fixture.options.max_feed_bytes = 10;
    let report = fixture.run(monday(), |url| match url.path() {
        "/v1/feeds/one" => tracks(&[A, B]),
        "/podcast/v1/feeds/one" => tracks(&[B]),
        "/podcast/v1/feeds/recent" => Ok(page(vec![feed("one", 1, 1, None)], None)),
        _ => list(url, vec![feed("one", 2, 2, Some(A))]),
    });
    assert_good(&report);
    assert_eq!(report.published, 2);
    assert_eq!(report.skipped_for_feed_limit, 0);
    assert_eq!(feed_bytes(&fixture, "one"), 20);
}

#[test]
fn a_track_read_can_give_a_skipped_feed_cover_space() {
    let mut fixture = Fixture::new();
    fixture.options.max_pair_bytes = 10;
    fixture.options.max_feed_bytes = 10;
    let report = fixture.run(monday(), |url| match url.path() {
        "/v1/feeds/one" => tracks(&[A]),
        _ => list(url, vec![feed("one", 1, 1, Some(A))]),
    });
    assert_good(&report);
    assert_eq!(report.published, 1);

    let report = fixture.run(monday() + TimeDelta::days(1), |url| match url.path() {
        "/v1/feeds/two" => tracks(&[B]),
        _ => list(
            url,
            vec![feed("one", 1, 1, Some(B)), feed("two", 1, 1, None)],
        ),
    });
    assert_good(&report);
    assert_eq!(report.skipped_for_feed_limit, 1);
    assert_eq!(
        fixture.downloads.calls,
        [(A.into(), None), (B.into(), None)]
    );
    assert!(fixture.copies(B).join("512.webp").is_file());
}

#[test]
fn a_feed_that_replaces_its_covers_stays_in_its_limit_until_the_removal() {
    let mut fixture = Fixture::new();
    fixture.options.max_pair_bytes = 10;
    fixture.options.max_feed_bytes = 10;
    let index = |cover: &'static str| {
        move |url: &Url| {
            list(
                url,
                vec![feed("one", 2, 0, Some(cover)), feed("two", 1, 0, Some(C))],
            )
        }
    };
    assert_good(&fixture.run(monday(), index(A)));
    // A state from an earlier image has no table for the earlier uses.
    fixture
        .db()
        .execute_batch("DROP TABLE earlier_uses")
        .unwrap();
    fixture.state = State::open(&fixture.db_file).unwrap();

    let report = fixture.run(monday() + TimeDelta::days(1), index(B));
    assert_good(&report);
    // The weekly check of C can be due, so the test examines only B.
    assert!(fixture.downloads.calls.iter().all(|(url, _)| url != B));
    assert_eq!(report.skipped_for_feed_limit, 1);
    fixture
        .db()
        .execute("UPDATE covers SET unused_days = 29 WHERE url = ?", [A])
        .unwrap();
    assert_eq!(
        fixture.run(monday() + TimeDelta::days(2), index(B)).removed,
        1
    );
    let report = fixture.run(monday() + TimeDelta::days(3), index(B));
    assert_good(&report);
    assert_eq!(report.published, 1);
}

#[test]
fn a_shared_cover_uses_the_disk_allowance_of_each_feed() {
    let mut fixture = Fixture::new();
    fixture.options.max_pair_bytes = 10;
    fixture.options.max_feed_bytes = 10;
    let report = fixture.run(monday(), |url| match url.path() {
        "/v1/feeds/one" => tracks(&[B]),
        "/v1/feeds/two" => tracks(&[C]),
        _ => list(
            url,
            vec![feed("one", 2, 1, Some(A)), feed("two", 1, 1, Some(A))],
        ),
    });
    assert_good(&report);
    assert_eq!(fixture.downloads.calls, [(A.into(), None)]);
    assert_eq!(report.skipped_for_feed_limit, 2);
}

#[test]
fn a_done_cover_with_no_files_needs_space_of_its_feed() {
    let mut fixture = Fixture::new();
    fixture.options.max_pair_bytes = 10;
    let index = |url: &Url| match url.path() {
        "/v1/feeds/one" => tracks(&[B]),
        _ => list(url, vec![feed("one", 1, 1, Some(A))]),
    };
    assert_good(&fixture.run(monday(), index));
    fs::remove_dir_all(fixture.copies(A)).unwrap();
    fixture.options.max_feed_bytes = 15;
    fixture.downloads.calls.clear();
    let report = fixture.run(monday() + TimeDelta::weeks(1), index);
    assert_good(&report);
    assert!(fixture.downloads.calls.iter().all(|(url, _)| url == B));
    assert_eq!(report.skipped_for_feed_limit, 1);
}

#[test]
fn a_304_with_no_condition_is_a_failure_with_a_delay() {
    let mut fixture = Fixture::new();
    let index = |url: &Url| list(url, vec![feed("one", 1, 0, Some(A))]);
    assert_good(&fixture.run(monday(), index));
    fixture
        .db()
        .execute(
            "UPDATE covers SET rules = 1, original_frames = 4, frames_192 = 4, frames_512 = 1",
            [],
        )
        .unwrap();
    fixture.downloads.answers = [OriginalOutcome::NotModified].into();
    let report = fixture.run(monday() + TimeDelta::hours(1), index);
    assert_eq!((report.downloads, report.issues.len()), (1, 1));
    assert_eq!(fixture.downloads.calls[1], (A.into(), None));
    assert_eq!(
        fixture.run(monday() + TimeDelta::hours(2), index).downloads,
        0
    );
    assert!(fixture.copies(A).join("512.webp").is_file());
}

#[test]
fn a_replacement_pair_counts_only_its_increase_for_the_total_and_feed_limits() {
    let mut fixture = Fixture::new();
    fixture.options.max_pair_bytes = 10;
    fixture.options.max_copy_bytes = 24;
    fixture.options.max_feed_bytes = 15;
    let index = |url: &Url| match url.path() {
        "/v1/feeds/one" => tracks(&[A]),
        _ => list(url, vec![feed("one", 1, 1, Some(A))]),
    };
    assert_good(&fixture.run(monday(), index));
    fixture.decode.copies = [b"1234567", b"12345678"];
    let report = fixture.run(monday() + TimeDelta::weeks(1), index);
    assert_good(&report);
    assert_eq!(report.published, 1);
    assert_eq!(report.skipped_for_feed_limit, 0);
    assert_eq!(feed_bytes(&fixture, "one"), 15);
}

#[test]
fn a_feed_limit_refuses_a_larger_pair_and_keeps_the_earlier_copies() {
    let mut fixture = Fixture::new();
    fixture.options.max_pair_bytes = 10;
    fixture.options.max_feed_bytes = 12;
    let index = |url: &Url| list(url, vec![feed("one", 1, 0, Some(A))]);
    assert_good(&fixture.run(monday(), index));
    fixture.decode.copies = [b"larger", b"largest"];
    let now = monday() + TimeDelta::weeks(1);
    let report = fixture.run(now, index);
    assert_good(&report);
    assert_eq!(report.skipped_for_feed_limit, 1);
    assert_eq!(report.published, 0);
    assert_eq!(
        fs::read(fixture.copies(A).join("192.webp")).unwrap(),
        b"small"
    );
    assert_eq!(
        fs::read(fixture.copies(A).join("512.webp")).unwrap(),
        b"large"
    );
    assert_eq!(
        fixture
            .db()
            .query_row("SELECT done, next_try FROM covers", [], |row| {
                Ok((row.get::<_, bool>(0)?, row.get::<_, i64>(1)?))
            })
            .unwrap(),
        (true, now.timestamp() + 7 * DAY),
    );
    assert_eq!(fixture.run(now + TimeDelta::days(6), index).downloads, 0);
}

#[test]
fn a_pair_over_the_total_limit_delays_the_retry_and_stops_downloads() {
    let mut fixture = Fixture::new();
    fixture.options.max_pair_bytes = 10;
    fixture.options.max_copy_bytes = 12;
    fixture.decode.copies = [b"larger", b"largest"];
    let report = fixture.run(monday(), |url| match url.path() {
        "/v1/feeds/one" => tracks(&[C]),
        _ => list(
            url,
            vec![feed("one", 2, 1, Some(A)), feed("two", 1, 0, Some(B))],
        ),
    });
    assert_good(&report);
    assert_eq!(report.disk_limit, Some(DiskLimit::CopyBytes));
    assert_eq!(fixture.downloads.calls, [(A.into(), None)]);
    assert_eq!(report.track_reads, 1);
    assert!(!fixture.copies(A).exists());
    assert_eq!(
        fixture
            .db()
            .query_row("SELECT next_try FROM covers WHERE url = ?", [A], |row| {
                row.get::<_, i64>(0)
            })
            .unwrap(),
        monday().timestamp() + DAY,
    );
}

#[test]
fn the_reserve_can_stop_the_second_copy_and_delay_an_unconditional_retry() {
    let mut fixture = Fixture::new();
    fixture.options.max_pair_bytes = 10;
    fixture.options.min_free_bytes = 20;
    let index = |url: &Url| list(url, vec![feed("one", 1, 0, Some(A))]);
    assert_good(&fixture.run(monday(), index));
    fixture.decode.copies = [b"longer", b"second"];
    let now = monday() + TimeDelta::weeks(1);
    let mut space = [40, 40, 40, 20].into_iter();
    let report = fixture.run_with_disk(now, index, |_| Ok(space.next().unwrap()));
    assert_good(&report);
    assert_eq!(report.disk_limit, Some(DiskLimit::FreeSpace));
    assert_eq!(
        fs::read(fixture.copies(A).join("192.webp")).unwrap(),
        b"longer"
    );
    assert_eq!(
        fs::read(fixture.copies(A).join("512.webp")).unwrap(),
        b"large"
    );
    assert_eq!(feed_bytes(&fixture, "one"), 11);
    assert_eq!(fixture.run(now, index).downloads, 0);
    assert_eq!(fixture.run(now + TimeDelta::days(1), index).published, 1);
    assert_eq!(fixture.downloads.calls[2], (A.into(), None));
}

#[test]
fn each_step_stops_at_its_time_limit_and_removal_follows() {
    const D: &str = "https://two.example/other";
    const OLD: &str = "https://two.example/old";
    const FIRST_TRACK: &str = "https://two.example/track/one";
    const NEXT_TRACK: &str = "https://two.example/track/two";
    let mut fixture = rule_fixture(&[A, B, C, D, OLD, FIRST_TRACK, NEXT_TRACK]);
    let earlier = |url: &Url| {
        list(
            url,
            vec![
                feed("check-one", 3, 0, Some(C)),
                feed("check-two", 2, 0, Some(D)),
                feed("old", 1, 0, Some(OLD)),
            ],
        )
    };
    let now = monday() + TimeDelta::weeks(1);
    assert_good(&fixture.run(monday(), earlier));
    fixture
        .db()
        .execute("UPDATE covers SET unused_days = 29 WHERE url = ?", [OLD])
        .unwrap();
    let index = |url: &Url| match url.path() {
        "/v1/feeds/new-one" => tracks(&[FIRST_TRACK, NEXT_TRACK]),
        _ => list(
            url,
            vec![
                feed("new-one", 5, 2, Some(A)),
                feed("new-two", 4, 0, Some(B)),
                feed("check-one", 3, 0, Some(C)),
                feed("check-two", 2, 0, Some(D)),
            ],
        ),
    };
    fixture.downloads.calls.clear();
    fixture.downloads.duration = Duration::from_secs(1);
    fixture.options.new_feed_covers_time = Duration::from_secs(1);
    fixture.options.new_track_covers_time = Duration::from_secs(1);
    fixture.options.check_time = Duration::from_secs(1);
    let report = fixture.run(now, index);
    assert_good(&report);
    let calls: Vec<_> = fixture
        .downloads
        .calls
        .iter()
        .map(|(url, _)| url.as_str())
        .collect();
    assert_eq!(calls, [A, FIRST_TRACK, C]);
    assert_eq!(report.skipped_for_time, 3);
    assert_eq!(report.removed, 1);
    assert!(!fixture.copies(OLD).exists());
    for (url, done, last_answer) in [
        (B, false, None),
        (NEXT_TRACK, false, None),
        (D, true, Some(monday().timestamp())),
    ] {
        let actual = fixture
            .db()
            .query_row(
                "SELECT done, last_answer, next_try, decode_attempt FROM covers WHERE url = ?",
                [url],
                |row| {
                    Ok((
                        row.get::<_, bool>(0)?,
                        row.get::<_, Option<i64>>(1)?,
                        row.get::<_, Option<i64>>(2)?,
                        row.get::<_, Option<i64>>(3)?,
                    ))
                },
            )
            .unwrap();
        assert_eq!(actual, (done, last_answer, None, last_answer));
    }

    fixture.downloads.calls.clear();
    let report = fixture.run(now + TimeDelta::hours(1), index);
    assert_good(&report);
    let calls: Vec<_> = fixture
        .downloads
        .calls
        .iter()
        .map(|(url, _)| url.as_str())
        .collect();
    assert_eq!(calls, [B, NEXT_TRACK, D]);
}

#[test]
fn a_feed_time_limit_applies_again_after_the_track_read() {
    let mut fixture = Fixture::new();
    fixture.options.feed_time = Duration::from_secs(2);
    fixture.downloads.duration = Duration::from_secs(1);
    fixture.decode.duration = Duration::from_secs(1);
    let report = fixture.run(monday(), |url| match url.path() {
        "/v1/feeds/one" => tracks(&[A, B]),
        "/v1/feeds/two" => tracks(&[C]),
        _ => list(
            url,
            vec![feed("one", 2, 2, Some(A)), feed("two", 1, 1, None)],
        ),
    });
    assert_good(&report);
    assert_eq!(report.skipped_for_time, 1);
    assert_eq!(
        fixture.downloads.calls,
        [(A.into(), None), (C.into(), None)]
    );
    assert!(!fixture.copies(B).exists());
}

#[test]
fn a_shared_cover_can_use_the_time_allowance_of_either_feed() {
    let mut fixture = Fixture::new();
    fixture.options.feed_time = Duration::from_secs(1);
    fixture.downloads.duration = Duration::from_secs(1);
    let report = fixture.run(monday(), |url| match url.path() {
        "/v1/feeds/one" => tracks(&[A, B]),
        "/v1/feeds/two" => tracks(&[B, C]),
        _ => list(
            url,
            vec![feed("one", 2, 2, Some(A)), feed("two", 1, 2, None)],
        ),
    });
    assert_good(&report);
    assert_eq!(report.skipped_for_time, 1);
    assert_eq!(
        fixture.downloads.calls,
        [(A.into(), None), (B.into(), None)]
    );
    assert!(!fixture.copies(C).exists());
}

#[test]
fn a_version_two_state_opens_without_a_schema_change() {
    let mut fixture = Fixture::new();
    let index = |url: &Url| list(url, vec![feed("one", 1, 0, Some(A))]);
    assert_good(&fixture.run(monday(), index));
    let db = fixture.db();
    let version = |name| {
        db.pragma_query_value(None, name, |row| row.get::<_, i64>(0))
            .unwrap()
    };
    assert_eq!(version("user_version"), 2);
    let schema = version("schema_version");
    fixture.state = State::open(&fixture.db_file).unwrap();
    assert_good(&fixture.run(monday(), index));
    assert_eq!(version("user_version"), 2);
    assert_eq!(version("schema_version"), schema);
    assert_eq!(feed_bytes(&fixture, "one"), 10);
}

#[test]
fn thirty_complete_days_remove_an_unused_cover() {
    let mut fixture = Fixture::new();
    let only_b = |url: &Url| list(url, vec![feed("owner", 2, 0, Some(B))]);
    assert_good(&fixture.run(monday(), |url| {
        list(url, vec![feed("owner", 1, 0, Some(A))])
    }));
    let failed = fixture.run(monday() + TimeDelta::days(1), |url| match url.path() {
        "/podcast/v1/feeds/recent" => Err(GuardError::Status(404)),
        _ => only_b(url),
    });
    assert_good(&failed);
    assert!(!failed.lists_complete);
    let db = fixture.db();
    assert_eq!(
        db.query_row("SELECT count(*) FROM uses", [], |row| row.get::<_, i64>(0))
            .unwrap(),
        2
    );
    let start = monday() + TimeDelta::days(2);
    for day in 0..30 {
        let now = start + TimeDelta::days(day);
        let report = fixture.run(now, |url| match (day, url.path()) {
            (12, "/podcast/v1/feeds/recent") => Err(GuardError::Status(404)),
            _ => only_b(url),
        });
        assert_good(&report);
        assert_eq!(report.removed, 0);
        assert_eq!(
            fixture
                .run(now, |url| {
                    if day == 12 {
                        Err(GuardError::Status(404))
                    } else {
                        only_b(url)
                    }
                })
                .removed,
            0
        );
        assert!(fixture.copies(A).join("192.webp").exists());
    }
    let last = fixture.run(start + TimeDelta::days(30), only_b);
    assert_good(&last);
    assert_eq!(last.removed, 1);
    assert!(!fixture.copies(A).exists());
    assert!(fixture.copies(B).join("512.webp").exists());
}

#[test]
fn empty_state_preserves_existing_copies_until_the_first_track_read() {
    let mut fixture = Fixture::new();
    let old = fixture.copies(A);
    fs::create_dir_all(&old).unwrap();
    fs::write(old.join("192.webp"), b"existing").unwrap();
    fs::write(old.join("512.webp"), b"existing").unwrap();
    for day in 0..=40 {
        let report = fixture.run(monday() + TimeDelta::days(day), |url| match url.path() {
            "/v1/feeds/one" if day < 40 => Err(GuardError::Status(404)),
            "/v1/feeds/one" => Ok(track_page(1, vec![], None)),
            _ => list(url, vec![feed("one", 1, 2, None)]),
        });
        assert_good(&report);
        assert!(old.join("512.webp").exists());
    }
    let report = fixture.run(monday() + TimeDelta::days(45), |url| match url.path() {
        "/v1/feeds/one" => Ok(track_page(1, vec![], None)),
        _ => list(url, vec![feed("one", 1, 2, None)]),
    });
    assert_good(&report);
    assert_eq!(
        fixture
            .db()
            .query_row("SELECT unused_days FROM covers", [], |row| row
                .get::<_, i64>(0))
            .unwrap(),
        1
    );
}

#[test]
fn a_failed_decode_self_test_stops_the_run_before_index_requests_or_state_changes() {
    let mut fixture = Fixture::new();
    let index = |url: &Url| list(url, vec![feed("one", 1, 0, Some(A))]);
    assert_eq!(fixture.run(monday(), index).published, 1);
    fs::remove_file(fixture.copies(A).join("192.webp")).unwrap();
    let cover_row = |db: &Connection| {
        db.query_row("SELECT * FROM covers", [], |row| {
            (0..row.as_ref().column_count())
                .map(|column| row.get::<_, rusqlite::types::Value>(column))
                .collect::<rusqlite::Result<Vec<_>>>()
        })
        .unwrap()
    };
    let before = cover_row(&fixture.db());
    fixture.decode.fail_self_test = true;
    let mut requests = 0;
    let report = fixture.run(monday() + TimeDelta::days(1), |url| {
        requests += 1;
        index(url)
    });
    let error = report.error.unwrap().to_string();
    assert!(error.contains("JPEG"), "{error}");
    assert!(error.contains("The decoder stopped."), "{error}");
    assert_eq!(requests, 0);
    assert_eq!(report.downloads, 0);
    assert_eq!(fixture.downloads.calls.len(), 1);
    assert_eq!(cover_row(&fixture.db()), before);
    assert_eq!(fs::read_dir(&fixture.options.work_dir).unwrap().count(), 0);
}

#[test]
fn stopped_decode_records_attempt_and_delays_the_next_download() {
    let mut fixture = Fixture::new();
    fixture.decode.outcome = Some(DecodeOutcome::Stopped("The decoder stopped.".into()));
    let index = |url: &Url| list(url, vec![feed("one", 1, 0, Some(A))]);
    assert_good(&fixture.run(monday(), index));
    assert_eq!(
        fixture
            .db()
            .query_row("SELECT next_try - decode_attempt FROM covers", [], |row| {
                row.get::<_, i64>(0)
            })
            .unwrap(),
        30 * DAY
    );
    assert_eq!(
        fixture.run(monday() + TimeDelta::days(29), index).downloads,
        0
    );
    fixture.decode.outcome = None;
    assert_eq!(
        fixture.run(monday() + TimeDelta::days(30), index).published,
        1
    );
}

#[test]
fn a_false_report_of_the_decoder_delays_one_cover_and_does_not_stop_the_run() {
    let done = |sides: Vec<SideResult>| DecodeOutcome::Done {
        original_frames: 1,
        sides,
    };
    let both = SIDES
        .map(|side| SideResult {
            side,
            kind: Kind::Still,
            frames: 1,
            bytes: 1,
        })
        .to_vec();
    // The first report has no copies. The second report names two copies that do not exist.
    for outcome in [done(Vec::new()), done(both)] {
        let mut fixture = Fixture::new();
        fixture.decode.outcome = Some(outcome);
        let index = |url: &Url| {
            list(
                url,
                vec![feed("one", 2, 0, Some(A)), feed("two", 1, 0, Some(C))],
            )
        };
        let report = fixture.run(monday(), index);
        assert_good(&report);
        // The run continued with the second cover.
        assert_eq!(report.downloads, 2);
        assert_eq!(report.published, 0);
        assert_eq!(report.issues.len(), 2);
        assert_eq!(
            fixture.run(monday() + TimeDelta::days(29), index).downloads,
            0
        );
        fixture.decode.outcome = None;
        assert_eq!(
            fixture.run(monday() + TimeDelta::days(30), index).published,
            2
        );
    }
}

#[test]
fn an_absent_feed_loses_its_track_uses_and_a_failed_track_read_does_not_stop_the_count() {
    let mut fixture = Fixture::new();
    let tracks = || {
        Ok(track_page(
            1,
            vec![json!({"track_image_url": C, "image_url": null})],
            None,
        ))
    };
    assert_good(&fixture.run(monday(), |url| match url.path() {
        "/v1/feeds/one" => tracks(),
        _ => list(url, vec![feed("one", 1, 2, None)]),
    }));
    assert!(fixture.copies(C).join("192.webp").exists());
    // Feed "one" leaves the index. Feed "two" stays, and each of its track reads fails.
    let later = |url: &Url| match url.path() {
        "/v1/feeds/two" => Err(GuardError::Status(500)),
        _ => list(url, vec![feed("two", 1, 2, None)]),
    };
    for day in 1..30 {
        let report = fixture.run(monday() + TimeDelta::days(day), later);
        assert_good(&report);
        assert!(report.lists_complete);
        assert_eq!(report.removed, 0, "day {day}");
    }
    let last = fixture.run(monday() + TimeDelta::days(30), later);
    assert_good(&last);
    assert_eq!(last.removed, 1);
    assert!(!fixture.copies(C).exists());
}

#[test]
fn a_feed_that_comes_back_gets_a_track_read_and_keeps_its_track_cover() {
    let mut fixture = Fixture::new();
    let with_one = |url: &Url| match url.path() {
        "/v1/feeds/one" => Ok(track_page(
            1,
            vec![json!({"track_image_url": C, "image_url": null})],
            None,
        )),
        _ => list(url, vec![feed("one", 1, 2, None)]),
    };
    assert_good(&fixture.run(monday(), with_one));
    let gone = fixture.run(monday() + TimeDelta::days(1), |url| list(url, Vec::new()));
    assert_good(&gone);
    assert!(gone.lists_complete);
    // The feed comes back with the same updated_at. Its track read is not due by the period.
    let back = fixture.run(monday() + TimeDelta::days(2), with_one);
    assert_good(&back);
    assert_eq!(back.track_reads, 1);
    for day in 3..=35 {
        let report = fixture.run(monday() + TimeDelta::days(day), with_one);
        assert_good(&report);
        assert_eq!(report.removed, 0, "day {day}");
    }
    assert!(fixture.copies(C).join("192.webp").exists());
}

// The method of ADR 0161 R-COVER-5 item 9. Each run is in one week, at a time with no check
// time of a key of these tests, so only the copy rules can make a cover due.

const GIF: &str = "https://one.example/art/Cover.GIF?size=large";
const PNG: &str = "https://one.example/art/cover.png?name=a.gif";

/// Key prefix 100 gives the check time on Friday, and the runs are on Monday.
fn rule_fixture(urls: &[&'static str]) -> Fixture {
    let mut fixture = Fixture::new();
    for (prefix, url) in (100..).zip(urls) {
        fixture.keys.0.insert(url, prefix);
    }
    fixture
}

fn frame_values(fixture: &Fixture, url: &str) -> [Option<u32>; 4] {
    fixture
        .db()
        .query_row(
            "SELECT original_frames, frames_192, frames_512, rules FROM covers WHERE url = ?",
            [url],
            |row| Ok([0, 1, 2, 3].map(|index| row.get(index).unwrap())),
        )
        .unwrap()
}

#[test]
fn older_rules_make_an_animated_original_with_a_still_copy_due_with_no_condition() {
    let mut fixture = rule_fixture(&[A]);
    fixture.decode.frames = (4, [4, 1]);
    let index = |url: &Url| list(url, vec![feed("one", 1, 0, Some(A))]);
    assert_good(&fixture.run(monday(), index));
    assert_eq!(
        frame_values(&fixture, A),
        [Some(4), Some(4), Some(1), Some(COPY_RULES)]
    );
    assert_good(&fixture.run(monday() + TimeDelta::hours(1), index));
    assert_eq!(fixture.downloads.calls.len(), 1);

    fixture
        .db()
        .execute("UPDATE covers SET rules = ?", [COPY_RULES - 1])
        .unwrap();
    fixture.decode.frames = (4, [4, 2]);
    let report = fixture.run(monday() + TimeDelta::hours(2), index);
    assert_good(&report);
    assert_eq!(report.published, 1);
    // The stored validators are not in the request.
    assert_eq!(fixture.downloads.calls[1], (A.into(), None));
    assert_eq!(
        frame_values(&fixture, A),
        [Some(4), Some(4), Some(2), Some(COPY_RULES)]
    );
    assert_good(&fixture.run(monday() + TimeDelta::hours(3), index));
    assert_eq!(fixture.downloads.calls.len(), 2);
}

#[test]
fn older_rules_do_not_make_two_animated_copies_or_a_still_original_due() {
    let mut fixture = rule_fixture(&[A, B]);
    let index = |url: &Url| {
        list(
            url,
            vec![feed("one", 2, 0, Some(A)), feed("two", 1, 0, Some(B))],
        )
    };
    assert_good(&fixture.run(monday(), index));
    assert_eq!(fixture.downloads.calls.len(), 2);
    let db = fixture.db();
    db.execute("UPDATE covers SET rules = ?", [COPY_RULES - 1])
        .unwrap();
    db.execute(
        "UPDATE covers SET original_frames = 9, frames_192 = 9, frames_512 = 5 WHERE url = ?",
        [A],
    )
    .unwrap();
    assert_eq!(frame_values(&fixture, B)[..3], [Some(1); 3]);
    assert_good(&fixture.run(monday() + TimeDelta::hours(1), index));
    assert_eq!(fixture.downloads.calls.len(), 2);
}

#[test]
fn row_with_no_frame_values_is_due_one_time_only_for_a_gif_path() {
    let mut fixture = rule_fixture(&[GIF, PNG]);
    let index = |url: &Url| {
        list(
            url,
            vec![feed("one", 2, 0, Some(GIF)), feed("two", 1, 0, Some(PNG))],
        )
    };
    assert_good(&fixture.run(monday(), index));
    assert_eq!(fixture.downloads.calls.len(), 2);
    // These are the values of a row from before schema version 2.
    fixture
        .db()
        .execute(
            "UPDATE covers SET original_frames = NULL, frames_192 = NULL, frames_512 = NULL, \
             rules = NULL",
            [],
        )
        .unwrap();

    assert_good(&fixture.run(monday() + TimeDelta::hours(1), index));
    assert_eq!(fixture.downloads.calls.len(), 3);
    assert_eq!(fixture.downloads.calls[2], (GIF.into(), None));
    // The GIF has one frame. The row has its values now, so the cover is not due again.
    assert_eq!(
        frame_values(&fixture, GIF),
        [Some(1), Some(1), Some(1), Some(COPY_RULES)]
    );
    assert_eq!(frame_values(&fixture, PNG), [None; 4]);
    assert_good(&fixture.run(monday() + TimeDelta::hours(2), index));
    assert_eq!(fixture.downloads.calls.len(), 3);
}

#[test]
fn each_list_request_asks_for_all_mediums() {
    let mut fixture = Fixture::new();
    let mut requests = Vec::new();
    assert_good(&fixture.run(monday(), |url| {
        let medium = url.query_pairs().find(|(name, _)| name == "medium");
        requests.push((url.path().to_owned(), medium.unwrap().1.into_owned()));
        let next = (requests.len() == 1).then_some("next");
        Ok(page(Vec::<Value>::new(), next))
    }));
    assert_eq!(
        requests,
        [
            "/v1/feeds/recent",
            "/v1/feeds/recent",
            "/podcast/v1/feeds/recent"
        ]
        .map(|path| (path.to_owned(), "all".to_owned()))
    );
}

#[test]
fn a_bad_list_record_keeps_the_other_feeds_and_removes_no_use() {
    let mut fixture = Fixture::new();
    let both = |url: &Url| {
        list(
            url,
            vec![feed("one", 2, 0, Some(A)), feed("two", 1, 0, Some(B))],
        )
    };
    assert_good(&fixture.run(monday(), both));

    let mut bad = feed("one", 2, 0, Some(A));
    bad["updated_at"] = Value::Null;
    let report = fixture.run(monday() + TimeDelta::minutes(30), |url| {
        list(url, vec![bad.clone(), feed("three", 3, 0, Some(C))])
    });
    assert_good(&report);
    assert!(!report.lists_complete);
    assert_eq!(report.issues.len(), 1, "{report:?}");
    assert_eq!(report.published, 1, "the good record gets its copy");
    let uses: u32 = fixture
        .db()
        .query_row("SELECT count(*) FROM uses", [], |row| row.get(0))
        .unwrap();
    assert_eq!(uses, 3);
}

#[test]
fn an_unsupported_original_downloads_again_only_after_a_change() {
    let mut fixture = Fixture::new();
    let index = |url: &Url| list(url, vec![feed("one", 1, 0, Some(A))]);
    let first = Validators {
        etag: Some("new".into()),
        last_modified: Some("date".into()),
        url: Some(A.into()),
    };
    fixture.decode.outcome = Some(DecodeOutcome::Unsupported("AVIF".into()));
    assert_good(&fixture.run(monday(), index));
    fixture
        .downloads
        .answers
        .push_back(OriginalOutcome::NotModified);
    let report = fixture.run(monday() + TimeDelta::days(1), index);
    assert_good(&report);
    // The 304 is the last request. A request with no condition would download the file again.
    assert_eq!(
        fixture.downloads.calls,
        [(A.into(), None), (A.into(), Some(first.clone()))]
    );
    assert_eq!(report.issues.len(), 1, "{report:?}");
    assert_good(&fixture.run(monday() + TimeDelta::days(2), index));
    assert_eq!(fixture.downloads.calls.len(), 2, "the delay doubles");

    fixture.decode.outcome = None;
    fixture.downloads.answers.push_back(body("png", A));
    let report = fixture.run(monday() + TimeDelta::days(3), index);
    assert_good(&report);
    assert_eq!(fixture.downloads.calls[2], (A.into(), Some(first)));
    assert_eq!(report.published, 1);
    let count = |sql: &str| {
        fixture
            .db()
            .query_row(sql, [], |row| row.get::<_, u32>(0))
            .unwrap()
    };
    assert_eq!(count("SELECT count(*) FROM unsupported"), 0);
}

#[test]
fn a_new_runner_version_downloads_an_unsupported_original_again() {
    let mut fixture = Fixture::new();
    let index = |url: &Url| list(url, vec![feed("one", 1, 0, Some(A))]);
    fixture.decode.outcome = Some(DecodeOutcome::Unsupported("AVIF".into()));
    assert_good(&fixture.run(monday(), index));
    fixture
        .db()
        .execute("UPDATE unsupported SET runner = 'earlier'", [])
        .unwrap();
    assert_good(&fixture.run(monday() + TimeDelta::days(1), index));
    assert_eq!(fixture.downloads.calls[1], (A.into(), None));
}

#[test]
fn the_production_pauses_have_the_values_of_the_rules() {
    let options = RunOptions::default();
    assert_eq!(options.index_pause, Duration::from_millis(500));
    assert_eq!(options.index_retry_pause, Duration::from_secs(30));
    assert_eq!(options.original_pause, Duration::from_millis(500));
}

#[test]
fn a_run_waits_after_each_answer_and_before_an_index_retry() {
    let pause = Duration::from_millis(50);
    let retry = Duration::from_millis(300);
    let mut fixture = Fixture::new();
    fixture.options.index_pause = pause;
    fixture.options.index_retry_pause = retry;
    fixture.options.original_pause = pause;
    let mut requests = Vec::new();
    let started = Instant::now();
    assert_good(&fixture.run(monday(), |url| {
        requests.push(Instant::now());
        if requests.len() == 1 {
            return Err(GuardError::Status(503));
        }
        list(
            url,
            vec![feed("one", 2, 0, Some(A)), feed("two", 1, 0, Some(C))],
        )
    }));
    assert_eq!(requests.len(), 3);
    assert!(requests[1] - requests[0] >= pause + retry);
    assert!(requests[2] - requests[1] >= pause);
    assert_eq!(fixture.downloads.calls.len(), 2);
    assert!(started.elapsed() >= retry + pause * 5);
}
