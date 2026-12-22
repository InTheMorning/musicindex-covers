use std::{
    collections::{BTreeSet, HashMap, HashSet},
    fs,
    path::{Path, PathBuf},
};

use anyhow::{Result, ensure};
use musicindex_runner_common::settings::setting;
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use url::Url;

use crate::{
    COPY_RULES, CoverKeys, Validators,
    catalog::{Feed, Group, Tracks},
    limits::CoverUse,
};

const SCHEMA: &str = "
    CREATE TABLE feeds (
        feed_group TEXT NOT NULL,
        guid TEXT NOT NULL,
        cover_url TEXT,
        newest INTEGER NOT NULL,
        present INTEGER NOT NULL,
        updated_at INTEGER,
        episode_count INTEGER,
        last_track_read INTEGER,
        failures INTEGER NOT NULL DEFAULT 0,
        next_try INTEGER,
        PRIMARY KEY (feed_group, guid)
    );
    CREATE TABLE covers (
        key TEXT PRIMARY KEY NOT NULL,
        url TEXT UNIQUE,
        host TEXT,
        done INTEGER NOT NULL DEFAULT 0,
        etag TEXT,
        last_modified TEXT,
        validator_url TEXT,
        last_answer INTEGER,
        failures INTEGER NOT NULL DEFAULT 0,
        next_try INTEGER,
        decode_attempt INTEGER,
        bytes_192 INTEGER NOT NULL DEFAULT 0,
        bytes_512 INTEGER NOT NULL DEFAULT 0,
        unused_days INTEGER NOT NULL DEFAULT 0,
        last_counted_day INTEGER
    );
    CREATE TABLE uses (
        feed_group TEXT NOT NULL,
        guid TEXT NOT NULL,
        url TEXT NOT NULL REFERENCES covers(url),
        source TEXT NOT NULL CHECK (source IN ('feed', 'track')),
        PRIMARY KEY (feed_group, guid, source, url),
        FOREIGN KEY (feed_group, guid) REFERENCES feeds(feed_group, guid)
    );
    CREATE INDEX uses_by_url ON uses(url, source);
    CREATE TABLE host_waits (
        host TEXT PRIMARY KEY NOT NULL,
        retry_at INTEGER NOT NULL
    );
    PRAGMA user_version = 1;
";

/// Version 2 adds the values of R-COVER-5 item 9 sub-item 1. A row from version 1 keeps
/// these values as NULL, thus as not known.
const VERSION_2: &str = "
    ALTER TABLE covers ADD COLUMN original_frames INTEGER;
    ALTER TABLE covers ADD COLUMN frames_192 INTEGER;
    ALTER TABLE covers ADD COLUMN frames_512 INTEGER;
    ALTER TABLE covers ADD COLUMN rules INTEGER;
    PRAGMA user_version = 2;
";

/// The feeds that used each cover, also after a use ends (ADR 0161 R-COVER-8 item 7). An earlier
/// image can open a state with this table, so the schema version does not change. The second
/// statement adds the uses of a state from an earlier image.
const EARLIER_USES: &str = "
    CREATE TABLE IF NOT EXISTS earlier_uses (
        key TEXT NOT NULL REFERENCES covers(key) ON DELETE CASCADE,
        feed_group TEXT NOT NULL,
        guid TEXT NOT NULL,
        PRIMARY KEY (key, feed_group, guid)
    ) WITHOUT ROWID;
    INSERT OR IGNORE INTO earlier_uses
        SELECT c.key, u.feed_group, u.guid FROM uses u JOIN covers c ON c.url = u.url;
";

/// The validators of the originals in a format that the decoder does not read (ADR 0161
/// R-COVER-2 item 10). The next try sends them, so it does not download the same original again.
/// A row is valid only for the runner version that made it, because a later version can read more
/// formats. An earlier image can open a state with this table.
const UNSUPPORTED: &str = "
    CREATE TABLE IF NOT EXISTS unsupported (
        key TEXT PRIMARY KEY NOT NULL REFERENCES covers(key) ON DELETE CASCADE,
        runner TEXT NOT NULL,
        etag TEXT,
        last_modified TEXT,
        validator_url TEXT NOT NULL
    ) WITHOUT ROWID;
";

/// The SQLite state of the cover runner.
#[derive(Debug)]
pub struct State {
    pub(crate) db: Connection,
    pub(crate) path: PathBuf,
}

impl State {
    /// Opens the SQLite state. Creates the schema or changes it to version 2 if necessary.
    ///
    /// # Errors
    /// Returns an error for an unsupported schema version or a SQLite or file error.
    pub fn open(path: &Path) -> Result<Self> {
        let mut db = Connection::open(path)?;
        db.pragma_update(None, "foreign_keys", true)?;
        let tx = db.transaction()?;
        let version: u32 = tx.pragma_query_value(None, "user_version", |row| row.get(0))?;
        match version {
            0 => {
                tx.execute_batch(SCHEMA)?;
                tx.execute_batch(VERSION_2)?;
            }
            1 => tx.execute_batch(VERSION_2)?,
            2 => {}
            _ => anyhow::bail!("The SQLite schema version is unsupported. Version {version}."),
        }
        tx.execute_batch(EARLIER_USES)?;
        tx.execute_batch(UNSUPPORTED)?;
        tx.commit()?;
        Ok(Self {
            db,
            path: fs::canonicalize(path)?,
        })
    }

    /// Opens the state at `COVERS_STATE` or `/state/covers.sqlite`.
    ///
    /// # Errors
    /// Returns an error if the state cannot open.
    pub fn from_env() -> Result<Self> {
        Self::open(Path::new(&setting("COVERS_STATE", "/state/covers.sqlite")))
    }

    pub(crate) fn save_feed(
        &mut self,
        group: Group,
        feed: &Feed,
        complete: bool,
        keys: &dyn CoverKeys,
    ) -> Result<()> {
        let tx = self.db.transaction()?;
        tx.execute(
            "INSERT INTO feeds (feed_group, guid, cover_url, newest, present, episode_count)
             VALUES (?1, ?2, ?3, ?4, 1, ?5) ON CONFLICT(feed_group, guid) DO UPDATE SET
             cover_url = CASE WHEN ?6 THEN excluded.cover_url ELSE coalesce(excluded.cover_url, cover_url) END,
             newest = excluded.newest, present = 1, episode_count = excluded.episode_count
             WHERE cover_url IS NOT (CASE WHEN ?6 THEN excluded.cover_url ELSE coalesce(excluded.cover_url, cover_url) END)
                OR newest <> excluded.newest OR NOT present OR episode_count IS NOT excluded.episode_count",
            params![group.name(), feed.feed_guid, feed.image_url, feed.newest(), feed.episode_count, complete],
        )?;
        if complete {
            tx.execute(
                "DELETE FROM uses WHERE feed_group = ? AND guid = ? AND source = 'feed' AND url IS NOT ?",
                params![group.name(), feed.feed_guid, feed.image_url],
            )?;
        }
        if let Some(url) = &feed.image_url {
            add_use(&tx, group, &feed.feed_guid, "feed", url, keys)?;
        }
        tx.commit()?;
        Ok(())
    }

    pub(crate) fn retire_absent(&mut self, feeds: &[(Group, Feed)]) -> Result<()> {
        let seen: HashSet<_> = feeds
            .iter()
            .map(|(group, feed)| (group.name(), feed.feed_guid.as_str()))
            .collect();
        let present = self
            .db
            .prepare("SELECT feed_group, guid FROM feeds WHERE present")?
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for (group, guid) in present {
            if seen.contains(&(group.as_str(), guid.as_str())) {
                continue;
            }
            let tx = self.db.transaction()?;
            tx.execute(
                // The track state goes too, so a feed that comes back gets a track read at once
                // and its track covers get their uses again before the day count ends.
                "UPDATE feeds SET cover_url = NULL, present = 0, updated_at = NULL, \
                 last_track_read = NULL WHERE feed_group = ? AND guid = ?",
                params![group, guid],
            )?;
            // A feed that the complete lists do not give is no user of its feed cover or of
            // its track covers (ADR 0161 R-COVER-7 item 2).
            tx.execute(
                "DELETE FROM uses WHERE feed_group = ? AND guid = ?",
                params![group, guid],
            )?;
            tx.commit()?;
        }
        Ok(())
    }

    pub(crate) fn track_state(&self, group: Group, guid: &str) -> Result<TrackState> {
        Ok(self.db.query_row(
            "SELECT updated_at, last_track_read, failures, next_try FROM feeds WHERE feed_group = ? AND guid = ?",
            params![group.name(), guid],
            |row| Ok(TrackState {
                updated_at: row.get(0)?,
                last_read: row.get(1)?,
                failures: row.get(2)?,
                next_try: row.get(3)?,
            }),
        )?)
    }

    pub(crate) fn save_tracks(
        &mut self,
        group: Group,
        guid: &str,
        tracks: (Tracks, BTreeSet<String>),
        now: i64,
        keys: &dyn CoverKeys,
    ) -> Result<()> {
        let tx = self.db.transaction()?;
        tx.execute(
            "UPDATE feeds SET updated_at = ?3, episode_count = ?4, last_track_read = ?5,
             failures = 0, next_try = NULL WHERE feed_group = ?1 AND guid = ?2",
            params![
                group.name(),
                guid,
                tracks.0.updated_at,
                tracks.0.episode_count,
                now
            ],
        )?;
        tx.execute(
            "DELETE FROM uses WHERE feed_group = ? AND guid = ? AND source = 'track'",
            params![group.name(), guid],
        )?;
        for url in tracks.1 {
            add_use(&tx, group, guid, "track", &url, keys)?;
        }
        tx.commit()?;
        Ok(())
    }

    pub(crate) fn track_failure(&self, group: Group, guid: &str, next_try: i64) -> Result<()> {
        self.db.execute("UPDATE feeds SET failures = failures + 1, next_try = ?3 WHERE feed_group = ?1 AND guid = ?2",
            params![group.name(), guid, next_try])?;
        Ok(())
    }

    pub(crate) fn inventory(&mut self, mut on_disk: HashMap<String, [u64; 2]>) -> Result<u64> {
        let known = self
            .db
            .prepare("SELECT key, bytes_192, bytes_512 FROM covers")?
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    [read_size(row, 1)?, read_size(row, 2)?],
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut total = 0_u64;
        for (key, stored) in known {
            let actual = on_disk.remove(&key).unwrap_or_default();
            total = total.saturating_add(actual[0]).saturating_add(actual[1]);
            if stored != actual {
                self.db.execute(
                    "UPDATE covers SET bytes_192 = ?2, bytes_512 = ?3 WHERE key = ?1",
                    params![key, i64::try_from(actual[0])?, i64::try_from(actual[1])?],
                )?;
            }
        }
        for (key, bytes) in on_disk {
            total = total.saturating_add(bytes[0]).saturating_add(bytes[1]);
            self.db.execute(
                "INSERT INTO covers (key, bytes_192, bytes_512) VALUES (?, ?, ?)",
                params![key, i64::try_from(bytes[0])?, i64::try_from(bytes[1])?],
            )?;
        }
        Ok(total)
    }

    pub(crate) fn covers(&self, feeds: bool) -> Result<Vec<Cover>> {
        let sql = "SELECT c.key, c.url, c.host, c.done, c.etag, c.last_modified, c.validator_url,
                          c.last_answer, c.failures, c.next_try, c.bytes_192, c.bytes_512,
                          c.original_frames, c.frames_192, c.frames_512, c.rules,
                          max(u.source = 'track')
                   FROM covers c
                   JOIN uses u ON c.url = u.url
                   JOIN feeds f ON u.feed_group = f.feed_group AND u.guid = f.guid
                   GROUP BY c.key
                   HAVING NOT ?1 OR max(u.source = 'feed')
                   ORDER BY max(CASE WHEN u.source = 'feed' THEN f.newest END) DESC, c.key";
        let mut statement = self.db.prepare(sql)?;
        Ok(statement
            .query_map([feeds], |row| {
                Ok(Cover {
                    key: row.get(0)?,
                    url: row.get(1)?,
                    host: row.get(2)?,
                    done: row.get(3)?,
                    is_track: row.get(16)?,
                    validators: Validators {
                        etag: row.get(4)?,
                        last_modified: row.get(5)?,
                        url: row.get(6)?,
                    },
                    last_answer: row.get(7)?,
                    failures: row.get(8)?,
                    next_try: row.get(9)?,
                    bytes: [read_size(row, 10)?, read_size(row, 11)?],
                    frames: match (row.get(12)?, row.get(13)?, row.get(14)?, row.get(15)?) {
                        (Some(original), Some(small), Some(large), Some(rules)) => Some(Frames {
                            original,
                            copies: [small, large],
                            rules,
                        }),
                        _ => None,
                    },
                })
            })?
            .collect::<rusqlite::Result<_>>()?)
    }

    /// Gives each cover with the feeds that use it. A cover that no feed uses comes with the feeds
    /// that used it, because its copies stay on the disk for 30 days (ADR 0161 R-COVER-8 item 7).
    pub(crate) fn cover_uses(&self) -> Result<Vec<CoverUse>> {
        let mut statement = self.db.prepare(
            "SELECT DISTINCT c.key, u.feed_group, u.guid, c.bytes_192, c.bytes_512
             FROM uses u JOIN covers c ON u.url = c.url
             UNION ALL
             SELECT c.key, e.feed_group, e.guid, c.bytes_192, c.bytes_512
             FROM earlier_uses e JOIN covers c ON e.key = c.key
             WHERE NOT EXISTS (SELECT 1 FROM uses WHERE uses.url = c.url)",
        )?;
        Ok(statement
            .query_map([], |row| {
                Ok(CoverUse {
                    key: row.get(0)?,
                    feed: (row.get(1)?, row.get(2)?),
                    bytes: [read_size(row, 3)?, read_size(row, 4)?],
                })
            })?
            .collect::<rusqlite::Result<_>>()?)
    }

    pub(crate) fn active_host_waits(&self, now: i64) -> Result<Vec<String>> {
        self.db
            .execute("DELETE FROM host_waits WHERE retry_at <= ?", [now])?;
        let mut query = self.db.prepare("SELECT host FROM host_waits")?;
        Ok(query
            .query_map([], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?)
    }

    pub(crate) fn save_host_wait(
        &mut self,
        key: &str,
        host: &str,
        now: i64,
        retry_at: i64,
    ) -> Result<()> {
        let tx = self.db.transaction()?;
        tx.execute(
            "INSERT INTO host_waits VALUES (?1, ?2) ON CONFLICT(host)
             DO UPDATE SET retry_at = max(retry_at, excluded.retry_at)",
            params![host, retry_at],
        )?;
        tx.execute(
            "UPDATE covers SET last_answer = ?2, next_try = ?3 WHERE key = ?1",
            params![key, now, retry_at],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub(crate) fn save_sizes(&self, key: &str, bytes: [u64; 2]) -> Result<()> {
        self.db.execute(
            "UPDATE covers SET bytes_192 = ?2, bytes_512 = ?3 WHERE key = ?1",
            params![key, i64::try_from(bytes[0])?, i64::try_from(bytes[1])?],
        )?;
        Ok(())
    }

    pub(crate) fn start_decode(&self, key: &str, now: i64, retry_at: i64) -> Result<()> {
        self.db.execute(
            "UPDATE covers SET decode_attempt = ?2, next_try = ?3 WHERE key = ?1",
            params![key, now, retry_at],
        )?;
        Ok(())
    }

    pub(crate) fn start_publish(&self, key: &str) -> Result<()> {
        self.db.execute(
            "UPDATE covers SET done = 0, next_try = NULL WHERE key = ?",
            [key],
        )?;
        Ok(())
    }

    /// Records a cover as done. `frames` is `None` after a 304, and the frame values stay.
    pub(crate) fn save_copy(
        &self,
        key: &str,
        bytes: [u64; 2],
        values: &Validators,
        now: i64,
        frames: Option<&Frames>,
    ) -> Result<()> {
        let tx = self.db.unchecked_transaction()?;
        tx.execute(
            "UPDATE covers SET done = 1, etag = ?2, last_modified = ?3, validator_url = ?4,
             last_answer = ?5, failures = 0, next_try = NULL, bytes_192 = ?6, bytes_512 = ?7 WHERE key = ?1",
            params![key, values.etag, values.last_modified, values.url, now, i64::try_from(bytes[0])?, i64::try_from(bytes[1])?],
        )?;
        if let Some(frames) = frames {
            tx.execute(
                "UPDATE covers SET original_frames = ?2, frames_192 = ?3, frames_512 = ?4, rules = ?5
                 WHERE key = ?1",
                params![key, frames.original, frames.copies[0], frames.copies[1], frames.rules],
            )?;
            tx.execute("DELETE FROM unsupported WHERE key = ?", [key])?;
        }
        tx.commit()?;
        Ok(())
    }

    pub(crate) fn cover_failure(&self, key: &str, now: i64, next_try: i64) -> Result<()> {
        self.db.execute(
            "UPDATE covers SET last_answer = ?2, failures = failures + 1, next_try = ?3 WHERE key = ?1",
            params![key, now, next_try],
        )?;
        Ok(())
    }

    /// Records the validators of an original in a format that the decoder does not read.
    pub(crate) fn save_unsupported(&self, key: &str, values: &Validators) -> Result<()> {
        if values.usable() {
            self.db.execute(
                "INSERT OR REPLACE INTO unsupported VALUES (?, ?, ?, ?, ?)",
                params![
                    key,
                    env!("CARGO_PKG_VERSION"),
                    values.etag,
                    values.last_modified,
                    values.url
                ],
            )?;
        }
        Ok(())
    }

    pub(crate) fn unsupported(&self, key: &str) -> Result<Option<Validators>> {
        Ok(self
            .db
            .query_row(
                "SELECT etag, last_modified, validator_url FROM unsupported
                 WHERE key = ? AND runner = ?",
                [key, env!("CARGO_PKG_VERSION")],
                |row| {
                    Ok(Validators {
                        etag: row.get(0)?,
                        last_modified: row.get(1)?,
                        url: row.get(2)?,
                    })
                },
            )
            .optional()?)
    }

    pub(crate) fn defer_publish(&self, key: &str, next_try: i64) -> Result<()> {
        self.db.execute(
            "UPDATE covers SET next_try = ?2 WHERE key = ?1",
            params![key, next_try],
        )?;
        Ok(())
    }

    /// Counts one day for each cover with no user.
    ///
    /// A cover with no URL is a copy that the run found on disk with no known user. Its count
    /// starts only after the first track read of each feed (ADR 0161 R-COVER-9 item 4). A cover
    /// with a URL counts at once, so a feed with failed track reads does not stop each removal.
    pub(crate) fn count_unused(&self, day: i64) -> Result<()> {
        self.db.execute(
            "UPDATE covers SET unused_days = unused_days + 1, last_counted_day = ?1
             WHERE (last_counted_day IS NULL OR last_counted_day < ?1)
             AND NOT EXISTS (SELECT 1 FROM uses WHERE uses.url = covers.url)
             AND (url IS NOT NULL OR NOT EXISTS (SELECT 1 FROM feeds WHERE present AND
                 (episode_count IS NULL OR episode_count <> 0) AND last_track_read IS NULL))",
            [day],
        )?;
        Ok(())
    }

    pub(crate) fn expired(&self) -> Result<Vec<String>> {
        let mut query = self.db.prepare(
            "SELECT key FROM covers WHERE unused_days >= 30
             AND NOT EXISTS (SELECT 1 FROM uses WHERE uses.url = covers.url)",
        )?;
        Ok(query
            .query_map([], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?)
    }

    pub(crate) fn forget_cover(&self, key: &str) -> Result<()> {
        self.db.execute("DELETE FROM covers WHERE key = ?", [key])?;
        Ok(())
    }
}

pub(crate) struct TrackState {
    pub(crate) updated_at: Option<i64>,
    pub(crate) last_read: Option<i64>,
    pub(crate) failures: u32,
    pub(crate) next_try: Option<i64>,
}

pub(crate) struct Cover {
    pub(crate) key: String,
    pub(crate) url: String,
    pub(crate) host: Option<String>,
    pub(crate) done: bool,
    pub(crate) is_track: bool,
    pub(crate) validators: Validators,
    pub(crate) last_answer: Option<i64>,
    pub(crate) failures: u32,
    pub(crate) next_try: Option<i64>,
    pub(crate) bytes: [u64; 2],
    /// `None` for a row from before schema version 2 that has no decode since then.
    pub(crate) frames: Option<Frames>,
}

/// The frame values of a cover (R-COVER-5 item 9 sub-item 1).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Frames {
    /// The frame count of the original.
    pub(crate) original: u32,
    /// The frame count of each copy, in the order of `SIDES`.
    pub(crate) copies: [u32; 2],
    /// The rule version of the copies.
    pub(crate) rules: u32,
}

impl Cover {
    /// Tells if a change of the copy rules makes the cover due (R-COVER-5 item 9).
    pub(crate) fn remake_due(&self) -> bool {
        if !self.done {
            return false;
        }
        match &self.frames {
            Some(frames) => {
                frames.rules < COPY_RULES && frames.original >= 2 && frames.copies.contains(&1)
            }
            // The values are not known. The decode records them, so the cover is due one time.
            None => Url::parse(&self.url).is_ok_and(|url| {
                url.path()
                    .get(url.path().len().saturating_sub(4)..)
                    .is_some_and(|end| end.eq_ignore_ascii_case(".gif"))
            }),
        }
    }
}

pub(crate) fn host(url: &str) -> Option<String> {
    Url::parse(url)
        .ok()?
        .host_str()
        .map(str::to_ascii_lowercase)
}

pub(crate) fn valid_key(key: &str) -> bool {
    key.len() == 32
        && key
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

fn add_use(
    tx: &Transaction<'_>,
    group: Group,
    guid: &str,
    source: &str,
    url: &str,
    keys: &dyn CoverKeys,
) -> Result<()> {
    let key = tx
        .query_row("SELECT key FROM covers WHERE url = ?", [url], |row| {
            row.get::<_, String>(0)
        })
        .optional()?;
    let key = match key {
        Some(key) => key,
        None => {
            let key = keys.key(url);
            ensure!(
                valid_key(&key),
                "The cover key must contain 32 lowercase hexadecimal digits."
            );
            let changed = tx.execute(
                "INSERT INTO covers (key, url, host) VALUES (?1, ?2, ?3)
                 ON CONFLICT(key) DO UPDATE SET url = excluded.url, host = excluded.host WHERE covers.url IS NULL",
                params![key, url, host(url)],
            )?;
            ensure!(changed == 1, "Two cover URLs have the same key.");
            key
        }
    };
    tx.execute(
        "INSERT OR IGNORE INTO uses VALUES (?, ?, ?, ?)",
        params![group.name(), guid, url, source],
    )?;
    tx.execute(
        "INSERT OR IGNORE INTO earlier_uses VALUES (?, ?, ?)",
        params![key, group.name(), guid],
    )?;
    tx.execute(
        "UPDATE covers SET unused_days = 0, last_counted_day = NULL
         WHERE key = ? AND (unused_days <> 0 OR last_counted_day IS NOT NULL)",
        [key],
    )?;
    Ok(())
}

fn read_size(row: &rusqlite::Row<'_>, index: usize) -> rusqlite::Result<u64> {
    let bytes = row.get::<_, i64>(index)?;
    u64::try_from(bytes).map_err(|_| rusqlite::Error::IntegralValueOutOfRange(index, bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_1_state_gets_the_frame_columns_and_keeps_its_rows() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("target/test-tmp");
        fs::create_dir_all(&root).unwrap();
        let dir = tempfile::tempdir_in(root).unwrap();
        let path = dir.path().join("old.sqlite");
        let old = Connection::open(&path).unwrap();
        old.execute_batch(SCHEMA).unwrap();
        old.execute(
            "INSERT INTO covers (key, url, host, done, etag, bytes_192, bytes_512)
             VALUES ('k', 'https://one.example/a.gif', 'one.example', 1, 'tag', 10, 20)",
            [],
        )
        .unwrap();
        drop(old);

        let columns = "user_version, key, done, etag, bytes_192, bytes_512, original_frames, \
                       frames_192, frames_512, rules";
        let read = |state: &State| {
            state
                .db
                .query_row(
                    &format!("SELECT {columns} FROM covers, pragma_user_version"),
                    [],
                    |row| {
                        Ok((
                            (row.get::<_, u32>(0)?, row.get::<_, String>(1)?),
                            (row.get::<_, bool>(2)?, row.get::<_, String>(3)?),
                            (row.get::<_, i64>(4)?, row.get::<_, i64>(5)?),
                            [6, 7, 8, 9].map(|index| row.get::<_, Option<u32>>(index).unwrap()),
                        ))
                    },
                )
                .unwrap()
        };
        let expected = (
            (2, "k".to_owned()),
            (true, "tag".to_owned()),
            (10, 20),
            [None; 4],
        );
        assert_eq!(read(&State::open(&path).unwrap()), expected);
        // A second open finds version 2 and changes nothing.
        assert_eq!(read(&State::open(&path).unwrap()), expected);
    }
}
