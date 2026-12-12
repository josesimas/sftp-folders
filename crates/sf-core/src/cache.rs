use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use sf_remote::{DirEntry, Metadata};

/// Short-lived metadata cache for one server, keyed by remote path.
///
/// File managers ask for the same attributes many times in a burst (each
/// Explorer open is preceded by lookups, and it probes for files such as
/// `desktop.ini` that are usually absent), so both hits and misses are kept.
#[derive(Debug)]
pub(crate) struct Cache {
    ttl: Duration,
    /// `None` records that the path does not exist.
    stats: HashMap<String, (Instant, Option<Metadata>)>,
    lists: HashMap<String, (Instant, Arc<Vec<DirEntry>>)>,
}

fn parent(path: &str) -> &str {
    match path.rfind('/') {
        Some(0) | None => "/",
        Some(i) => &path[..i],
    }
}

fn name(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

impl Cache {
    pub fn new(ttl: Duration) -> Self {
        Self {
            ttl,
            stats: HashMap::new(),
            lists: HashMap::new(),
        }
    }

    fn fresh(&self, at: Instant) -> bool {
        at.elapsed() < self.ttl
    }

    /// `Some(None)` means "known not to exist".
    pub fn stat(&self, path: &str) -> Option<Option<Metadata>> {
        if let Some((at, meta)) = self.stats.get(path)
            && self.fresh(*at)
        {
            return Some(meta.clone());
        }
        // A fresh listing of the parent answers for all its children,
        // including the ones that are absent.
        let (at, entries) = self.lists.get(parent(path))?;
        if !self.fresh(*at) || path == "/" {
            return None;
        }
        let wanted = name(path);
        Some(
            entries
                .iter()
                .find(|e| e.name == wanted)
                .map(|e| e.metadata.clone()),
        )
    }

    pub fn put_stat(&mut self, path: &str, meta: Option<Metadata>) {
        self.prune();
        self.stats.insert(path.to_owned(), (Instant::now(), meta));
    }

    pub fn list(&self, path: &str) -> Option<Arc<Vec<DirEntry>>> {
        let (at, entries) = self.lists.get(path)?;
        self.fresh(*at).then(|| entries.clone())
    }

    pub fn put_list(&mut self, path: &str, entries: Arc<Vec<DirEntry>>) {
        self.prune();
        self.lists
            .insert(path.to_owned(), (Instant::now(), entries));
    }

    /// Forgets one path after it was created, written or removed.
    pub fn invalidate(&mut self, path: &str) {
        self.stats.remove(path);
        self.lists.remove(path);
        self.lists.remove(parent(path));
    }

    /// Forgets everything, after a change that affects a whole subtree.
    pub fn clear(&mut self) {
        self.stats.clear();
        self.lists.clear();
    }

    /// Keeps the maps from growing without bound on a long browse.
    fn prune(&mut self) {
        const LIMIT: usize = 4096;
        if self.stats.len() + self.lists.len() < LIMIT {
            return;
        }
        let ttl = self.ttl;
        self.stats.retain(|_, (at, _)| at.elapsed() < ttl);
        self.lists.retain(|_, (at, _)| at.elapsed() < ttl);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sf_remote::FileKind;

    fn meta(size: u64) -> Metadata {
        Metadata {
            kind: FileKind::File,
            size,
            modified: None,
            accessed: None,
            permissions: None,
        }
    }

    #[test]
    fn stats_hit_miss_and_negative() {
        let mut cache = Cache::new(Duration::from_secs(60));
        assert_eq!(cache.stat("/a"), None);
        cache.put_stat("/a", Some(meta(1)));
        cache.put_stat("/gone", None);
        assert_eq!(cache.stat("/a"), Some(Some(meta(1))));
        assert_eq!(cache.stat("/gone"), Some(None));
        cache.invalidate("/a");
        assert_eq!(cache.stat("/a"), None);
    }

    #[test]
    fn listing_answers_for_children() {
        let mut cache = Cache::new(Duration::from_secs(60));
        let entries = Arc::new(vec![DirEntry {
            name: "x".into(),
            metadata: meta(7),
        }]);
        cache.put_list("/dir", entries);
        assert_eq!(cache.stat("/dir/x"), Some(Some(meta(7))));
        assert_eq!(cache.stat("/dir/desktop.ini"), Some(None));
        assert_eq!(cache.stat("/other/x"), None);

        // Changing a child drops the parent's listing too.
        cache.invalidate("/dir/x");
        assert!(cache.list("/dir").is_none());
        assert_eq!(cache.stat("/dir/x"), None);
    }

    #[test]
    fn entries_expire() {
        let mut cache = Cache::new(Duration::ZERO);
        cache.put_stat("/a", Some(meta(1)));
        cache.put_list("/", Arc::new(Vec::new()));
        assert_eq!(cache.stat("/a"), None);
        assert!(cache.list("/").is_none());
    }
}
