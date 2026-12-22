use std::collections::{BTreeSet, HashSet};

use chrono::TimeDelta;
use musicindex_fetch_guard::GuardError;
use musicindex_runner_common::index::{IndexError, IndexReader};
use serde::{Deserialize, de::DeserializeOwned};
use sha2::Digest;
use url::Url;

use crate::RunReport;

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(crate) enum Group {
    Music,
    Podcast,
}

impl Group {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Music => "music",
            Self::Podcast => "podcast",
        }
    }

    fn path(self) -> Vec<&'static str> {
        match self {
            Self::Music => vec!["v1", "feeds"],
            Self::Podcast => vec!["podcast", "v1", "feeds"],
        }
    }
}

#[derive(Debug, Deserialize)]
pub(crate) struct Feed {
    pub(crate) feed_guid: String,
    pub(crate) image_url: Option<String>,
    pub(crate) updated_at: i64,
    pub(crate) episode_count: Option<i64>,
    pub(crate) newest_item_at: Option<i64>,
    pub(crate) created_at: Option<i64>,
}

impl Feed {
    pub(crate) fn newest(&self) -> i64 {
        self.newest_item_at
            .or(self.created_at)
            .unwrap_or(self.updated_at)
    }
}

#[derive(Deserialize)]
pub(crate) struct Tracks {
    pub(crate) updated_at: i64,
    pub(crate) episode_count: Option<i64>,
    tracks: Vec<Track>,
}

#[derive(Deserialize)]
struct Track {
    track_image_url: Option<String>,
    image_url: Option<String>,
}

#[derive(Deserialize)]
struct Page<T> {
    data: T,
    pagination: Pagination,
}

#[derive(Deserialize)]
struct Pagination {
    has_more: bool,
    cursor: Option<String>,
}

pub(crate) fn interval(group: Group, guid: &str) -> TimeDelta {
    let digest = sha2::Sha256::digest(format!("{}:{guid}", group.name()));
    let prefix = u32::from_be_bytes([digest[0], digest[1], digest[2], digest[3]]);
    TimeDelta::days(i64::from(23 + prefix % 8))
}

pub(crate) struct Catalog<F> {
    reader: IndexReader<F>,
}

impl<F: FnMut(&Url) -> Result<Vec<u8>, GuardError>> Catalog<F> {
    pub(crate) fn new(reader: IndexReader<F>) -> Self {
        Self { reader }
    }

    pub(crate) fn lists(&mut self, report: &mut RunReport) -> Vec<(Group, Feed)> {
        let mut feeds = Vec::new();
        let mut seen = HashSet::new();
        report.lists_complete = true;
        for group in [Group::Music, Group::Podcast] {
            let mut path = group.path();
            path.push("recent");
            let mut bad = 0_usize;
            let result = self.pages(&path, ("medium", "all"), |items: Vec<serde_json::Value>| {
                for item in items {
                    // One bad record must not stop the other feeds of the group.
                    let Ok(feed) = serde_json::from_value::<Feed>(item) else {
                        bad += 1;
                        continue;
                    };
                    if seen.insert((group, feed.feed_guid.clone())) {
                        feeds.push((group, feed));
                    }
                }
                Ok(())
            });
            if bad > 0 {
                // The run does not know these feeds, so it removes no use (R-COVER-7 item 2).
                report.lists_complete = false;
                report.issues.push(format!(
                    "The {} feed list has bad records. Count: {bad}.",
                    group.name()
                ));
            }
            if let Err(error) = result {
                report.lists_complete = false;
                report.index_throttled = error.is_throttled();
                report
                    .issues
                    .push(format!("The {} feed list failed. {error}", group.name()));
                if report.index_throttled {
                    break;
                }
            }
        }
        feeds.sort_by_key(|(_, feed)| std::cmp::Reverse(feed.newest()));
        feeds
    }

    pub(crate) fn tracks(
        &mut self,
        group: Group,
        guid: &str,
    ) -> Result<(Tracks, BTreeSet<String>), IndexError> {
        let mut path = group.path();
        path.push(guid);
        let mut metadata: Option<Tracks> = None;
        let mut covers = BTreeSet::new();
        self.pages(&path, ("include", "tracks"), |mut page: Tracks| {
            if metadata.as_ref().is_some_and(|first| {
                first.updated_at != page.updated_at || first.episode_count != page.episode_count
            }) {
                return Err(IndexError::failed(
                    "The feed changed during the track read.",
                ));
            }
            for track in page.tracks.drain(..) {
                covers.extend(
                    [track.track_image_url, track.image_url]
                        .into_iter()
                        .flatten(),
                );
            }
            metadata = Some(page);
            Ok(())
        })?;
        let metadata =
            metadata.ok_or_else(|| IndexError::failed("The track read has no pages."))?;
        Ok((metadata, covers))
    }

    fn pages<T: DeserializeOwned>(
        &mut self,
        path: &[&str],
        filter: (&str, &str),
        mut receive: impl FnMut(T) -> Result<(), IndexError>,
    ) -> Result<(), IndexError> {
        let mut cursor: Option<String> = None;
        let mut seen = HashSet::new();
        loop {
            let mut query = vec![filter, ("limit", "200")];
            if let Some(cursor) = &cursor {
                query.push(("cursor", cursor));
            }
            let page: Page<T> = self
                .reader
                .get_raw(path, &query)?
                .ok_or_else(|| IndexError::failed("The index returned HTTP 404."))?;
            receive(page.data)?;
            if !page.pagination.has_more {
                return Ok(());
            }
            cursor = page
                .pagination
                .cursor
                .filter(|next| !next.is_empty() && seen.insert(next.clone()));
            if cursor.is_none() {
                return Err(IndexError::failed("The index did not give a new cursor."));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_guid_spreads_the_track_reads_over_23_to_30_days() {
        for group in [Group::Music, Group::Podcast] {
            let days: BTreeSet<_> = (0..200)
                .map(|n| interval(group, &format!("feed-{n}")).num_days())
                .collect();
            assert_eq!(days, (23..=30).collect());
        }
        assert_eq!(
            interval(Group::Music, "feed-1"),
            interval(Group::Music, "feed-1")
        );
    }
}
