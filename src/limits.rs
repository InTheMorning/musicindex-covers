use std::{collections::HashMap, time::Duration};

type FeedId = (String, String);

pub(crate) struct CoverUse {
    pub(crate) key: String,
    pub(crate) feed: FeedId,
    pub(crate) bytes: [u64; 2],
}

#[derive(Default)]
struct FeedUse {
    bytes: u64,
    time: Duration,
}

#[derive(Default)]
pub(crate) struct FeedLimits {
    feeds: HashMap<FeedId, FeedUse>,
    owners: HashMap<String, Vec<FeedId>>,
}

impl FeedLimits {
    pub(crate) fn refresh(&mut self, uses: Vec<CoverUse>) {
        self.owners.clear();
        for usage in self.feeds.values_mut() {
            usage.bytes = 0;
        }
        for CoverUse { key, feed, bytes } in uses {
            let usage = self.feeds.entry(feed.clone()).or_default();
            usage.bytes = usage
                .bytes
                .saturating_add(bytes[0])
                .saturating_add(bytes[1]);
            self.owners.entry(key).or_default().push(feed);
        }
    }

    pub(crate) fn has_time(&self, key: &str, limit: Duration) -> bool {
        self.owners[key]
            .iter()
            .any(|feed| self.feeds[feed].time < limit)
    }

    pub(crate) fn has_space(&self, key: &str, size: u64, earlier: u64, limit: u64) -> bool {
        self.owners[key].iter().any(|feed| {
            self.feeds[feed]
                .bytes
                .saturating_sub(earlier)
                .checked_add(size)
                .is_some_and(|bytes| bytes <= limit)
        })
    }

    pub(crate) fn add_time(&mut self, key: &str, time: Duration) {
        for feed in &self.owners[key] {
            let usage = self
                .feeds
                .get_mut(feed)
                .expect("The cover feed is in the limits.");
            usage.time = usage.time.saturating_add(time);
        }
    }

    pub(crate) fn replace_bytes(&mut self, key: &str, earlier: u64, size: u64) {
        for feed in &self.owners[key] {
            let usage = self
                .feeds
                .get_mut(feed)
                .expect("The cover feed is in the limits.");
            usage.bytes = usage.bytes.saturating_sub(earlier).saturating_add(size);
        }
    }
}
