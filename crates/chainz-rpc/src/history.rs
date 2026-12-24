//! Persistent per-endpoint health history (`<state_dir>/health.json`).
//!
//! The gateway reads the file too: it refreshes its capability tags (which
//! steer archive and trace reads) whenever the file changes.

use std::collections::{BTreeMap, VecDeque};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use crate::capabilities::Capabilities;
use crate::error::ErrorClass;
use crate::probe::ProbeResult;

const FILE_NAME: &str = "health.json";
/// Where a `health.json` that does not parse is moved, so that it is never
/// overwritten unseen.
const CORRUPT_NAME: &str = "health.json.corrupt";
const LOCK_NAME: &str = "health.lock";
const FORMAT_VERSION: u32 = 1;

/// One recorded probe outcome.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct HealthSample {
    /// When the sample was taken, in unix milliseconds.
    pub at_ms: u64,
    /// Probe latency in milliseconds (saturating).
    pub latency_ms: u32,
    /// Head block, when the probe succeeded.
    pub head: Option<u64>,
    /// Error class, when the probe failed.
    pub error: Option<ErrorClass>,
}

impl HealthSample {
    /// The latency, if the probe succeeded.
    pub fn ok_latency_ms(&self) -> Option<u32> {
        self.error.is_none().then_some(self.latency_ms)
    }

    /// A sample from a probe result that came in at `at_ms`.
    pub fn from_probe(result: &ProbeResult, at_ms: u64) -> Self {
        HealthSample {
            at_ms,
            latency_ms: chainz_os::millis(result.latency),
            head: result.head,
            error: result.error.as_ref().map(|e| e.class()),
        }
    }
}

/// The endpoint a history belongs to: its chain, its name, and the URL it
/// is configured with (as written, `${VAR}`s unexpanded). Each URL has a
/// history of its own: another node's samples and capabilities say nothing
/// about this one, whether the name moved to a new URL or two chains
/// sharing an ID (a fork and its parent) both have an endpoint of that
/// name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EndpointId<'a> {
    pub chain_id: u64,
    pub name: &'a str,
    /// The endpoint's configured URL.
    pub url: &'a str,
}

impl<'a> EndpointId<'a> {
    /// Endpoint `name` of chain `chain_id`, configured as `url`.
    pub fn new(chain_id: u64, name: &'a str, url: &'a str) -> Self {
        EndpointId {
            chain_id,
            name,
            url,
        }
    }

    fn key(&self) -> Key {
        Key {
            url: Some(fingerprint(self.url)),
            ..self.any_url()
        }
    }

    /// The key of a history written before URLs were kept.
    fn any_url(&self) -> Key {
        Key {
            chain_id: self.chain_id,
            endpoint: self.name.to_string(),
            url: None,
        }
    }
}

/// An [`EndpointId`] as the file spells it.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize)]
struct Key {
    chain_id: u64,
    endpoint: String,
    /// The [`fingerprint`] of the URL; `None` in files written before it
    /// was kept: the history of whichever URL is recorded first.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    url: Option<String>,
}

/// A stable digest of a configured URL (FNV-1a, 64 bits, as hex): enough to
/// tell two URLs apart without writing either into the file.
fn fingerprint(url: &str) -> String {
    let hash = url.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3)
    });
    format!("{hash:016x}")
}

#[derive(Debug, Clone, Default)]
struct Entry {
    samples: VecDeque<HealthSample>,
    capabilities: Option<Capabilities>,
}

impl Entry {
    /// When it was last added to, in unix milliseconds.
    fn last_ms(&self) -> u64 {
        self.samples.back().map_or(0, |s| s.at_ms)
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
struct FileFormat {
    version: u32,
    endpoints: Vec<FileEntry>,
}

#[derive(serde::Deserialize)]
struct FileVersion {
    version: u32,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct FileEntry {
    #[serde(flatten)]
    key: Key,
    #[serde(default)]
    samples: Vec<HealthSample>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    capabilities: Option<Capabilities>,
}

/// Ring buffer ([`HealthStore::CAPACITY`] samples) per endpoint
/// ([`EndpointId`]) plus cached capabilities, persisted as
/// `<state_dir>/health.json`.
///
/// Saving merges with whatever other processes wrote in the meantime, so
/// concurrent writers do not lose each other's samples.
#[derive(Debug, Clone)]
pub struct HealthStore {
    /// Where it is saved; `None` for a store with nowhere to go.
    dir: Option<PathBuf>,
    entries: BTreeMap<Key, Entry>,
}

impl HealthStore {
    /// Samples kept per endpoint.
    pub const CAPACITY: usize = 64;

    /// Histories kept per chain ID and endpoint name, the most recently
    /// added to: URLs no longer configured would pile up otherwise.
    const URLS_PER_NAME: usize = 8;

    /// The file a store in `state_dir` lives in.
    pub fn path(state_dir: &Path) -> PathBuf {
        state_dir.join(FILE_NAME)
    }

    /// Load the store from `state_dir`. A missing file is an empty store.
    /// A file that does not parse is moved aside to `health.json.corrupt`
    /// (so no save overwrites it unseen) and reported as an
    /// [`io::ErrorKind::InvalidData`] error. A file of another format
    /// version (a newer chainz wrote it) is left alone, and is an
    /// `InvalidData` error here and on every save. Other I/O errors (e.g.
    /// permissions) are returned as they are. After an error, a caller that
    /// carries on uses [`HealthStore::new`].
    pub fn load(state_dir: &Path) -> io::Result<Self> {
        let path = Self::path(state_dir);
        let entries = match read_entries(&path)? {
            Some(entries) => entries,
            None => {
                // Re-checked under the lock: another process may have just
                // replaced the file with a good one.
                let lock = lock(state_dir)?;
                match read_entries(&path)? {
                    Some(entries) => entries,
                    None => {
                        let aside = move_aside(state_dir)?;
                        drop(lock);
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            format!(
                                "{} did not parse; moved it to {}",
                                path.display(),
                                aside.display()
                            ),
                        ));
                    }
                }
            }
        };
        Ok(HealthStore {
            dir: Some(state_dir.to_path_buf()),
            entries,
        })
    }

    /// An empty store that saves to `state_dir` (merging with what is there
    /// by then).
    pub fn new(state_dir: &Path) -> Self {
        HealthStore {
            dir: Some(state_dir.to_path_buf()),
            entries: BTreeMap::new(),
        }
    }

    /// An empty store that is never saved ([`save`](Self::save) fails).
    pub fn empty() -> Self {
        HealthStore {
            dir: None,
            entries: BTreeMap::new(),
        }
    }

    /// Append a sample, evicting the oldest beyond [`Self::CAPACITY`].
    pub fn record(&mut self, id: EndpointId<'_>, sample: HealthSample) {
        let entry = self.entry_mut(id);
        entry.samples.push_back(sample);
        while entry.samples.len() > Self::CAPACITY {
            entry.samples.pop_front();
        }
    }

    /// All samples for an endpoint, oldest first.
    pub fn samples(&self, id: EndpointId<'_>) -> Vec<HealthSample> {
        self.entry(id)
            .map(|e| e.samples.iter().cloned().collect())
            .unwrap_or_default()
    }

    /// The most recent sample for an endpoint.
    pub fn latest(&self, id: EndpointId<'_>) -> Option<&HealthSample> {
        self.entry(id)?.samples.back()
    }

    /// Cached capabilities for an endpoint.
    pub fn capabilities(&self, id: EndpointId<'_>) -> Option<&Capabilities> {
        self.entry(id)?.capabilities.as_ref()
    }

    /// Replace the cached capabilities for an endpoint.
    pub fn set_capabilities(&mut self, id: EndpointId<'_>, caps: Capabilities) {
        self.entry_mut(id).capabilities = Some(caps);
    }

    /// The capability tags to show for an endpoint: the cached ones, else
    /// `ws` for a websocket endpoint (which is never probed).
    pub fn tags(&self, id: EndpointId<'_>, websocket: bool) -> Vec<String> {
        match self.capabilities(id) {
            Some(capabilities) => capabilities.tags(),
            None if websocket => vec!["ws".to_string()],
            None => Vec::new(),
        }
    }

    /// [`save`](Self::save), and on failure the warning to show:
    /// `health history not saved: …`.
    pub fn save_or_warn(&self) -> Option<String> {
        self.save()
            .err()
            .map(|e| format!("health history not saved: {e}"))
    }

    /// Under an exclusive lock file `<state_dir>/health.lock`, re-read the
    /// file, merge this store's samples and capabilities into it, and write
    /// it atomically (tempfile + fsync + rename, mode 0600, dir 0700).
    ///
    /// Merging is idempotent: samples are de-duplicated, ordered by time and
    /// trimmed to [`Self::CAPACITY`]; for capabilities the most recently
    /// probed wins.
    pub fn save(&self) -> io::Result<()> {
        let Some(dir) = &self.dir else {
            return Err(io::Error::other("the health store has no state directory"));
        };
        let _lock = lock(dir)?;
        let path = Self::path(dir);
        let mut merged = match read_entries(&path)? {
            Some(entries) => entries,
            None => {
                move_aside(dir)?;
                BTreeMap::new()
            }
        };
        for (key, ours) in &self.entries {
            let theirs = merged.entry(key.clone()).or_default();
            merge_entry(theirs, ours);
        }
        drop_claimed(&mut merged);
        drop_old_urls(&mut merged);
        let file = FileFormat {
            version: FORMAT_VERSION,
            endpoints: merged
                .into_iter()
                .map(|(key, e)| FileEntry {
                    key,
                    samples: e.samples.into(),
                    capabilities: e.capabilities,
                })
                .collect(),
        };
        let json = serde_json::to_vec_pretty(&file).map_err(io::Error::other)?;
        chainz_os::write_private(&path, &json)
    }

    fn entry(&self, id: EndpointId<'_>) -> Option<&Entry> {
        self.entries
            .get(&id.key())
            .or_else(|| self.entries.get(&id.any_url()))
    }

    fn entry_mut(&mut self, id: EndpointId<'_>) -> &mut Entry {
        let unclaimed = self.entries.remove(&id.any_url());
        self.entries
            .entry(id.key())
            .or_insert_with(|| unclaimed.unwrap_or_default())
    }
}

/// Drop each history without a URL whose chain ID and endpoint name have
/// one with: that URL took it over ([`HealthStore::record`]).
fn drop_claimed(entries: &mut BTreeMap<Key, Entry>) {
    let claimed: Vec<Key> = entries
        .keys()
        .filter(|key| key.url.is_some())
        .map(|key| Key {
            url: None,
            ..key.clone()
        })
        .collect();
    for key in claimed {
        entries.remove(&key);
    }
}

/// Keep the [`HealthStore::URLS_PER_NAME`] histories last added to of each
/// chain ID and endpoint name.
fn drop_old_urls(entries: &mut BTreeMap<Key, Entry>) {
    let mut by_name: BTreeMap<(u64, String), Vec<(u64, Key)>> = BTreeMap::new();
    for (key, entry) in entries.iter() {
        by_name
            .entry((key.chain_id, key.endpoint.clone()))
            .or_default()
            .push((entry.last_ms(), key.clone()));
    }
    for mut urls in by_name.into_values() {
        urls.sort_by(|a, b| b.cmp(a));
        for (_, key) in urls.into_iter().skip(HealthStore::URLS_PER_NAME) {
            entries.remove(&key);
        }
    }
}

fn merge_entry(into: &mut Entry, ours: &Entry) {
    for s in &ours.samples {
        if !into.samples.contains(s) {
            into.samples.push_back(s.clone());
        }
    }
    into.samples.make_contiguous().sort_by_key(|s| s.at_ms);
    while into.samples.len() > HealthStore::CAPACITY {
        into.samples.pop_front();
    }
    if let Some(caps) = &ours.capabilities {
        let newer = match &into.capabilities {
            None => true,
            Some(existing) => caps.probed_at >= existing.probed_at,
        };
        if newer {
            into.capabilities = Some(caps.clone());
        }
    }
}

/// Take `<state_dir>/health.lock` (creating the directory); released
/// when the returned file closes.
fn lock(state_dir: &Path) -> io::Result<fs::File> {
    chainz_os::lock_file(&state_dir.join(LOCK_NAME))
}

/// Move a `health.json` that does not parse to `health.json.corrupt`
/// (replacing an older one). Call under the lock.
fn move_aside(state_dir: &Path) -> io::Result<PathBuf> {
    let aside = state_dir.join(CORRUPT_NAME);
    fs::rename(HealthStore::path(state_dir), &aside)?;
    Ok(aside)
}

/// The entries in `path`: empty when it does not exist, `None` when it
/// does not parse, an `InvalidData` error when another format version
/// wrote it.
fn read_entries(path: &Path) -> io::Result<Option<BTreeMap<Key, Entry>>> {
    let bytes = match fs::read(path) {
        Ok(b) => b,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Some(BTreeMap::new())),
        Err(e) => return Err(e),
    };
    if let Ok(FileVersion { version }) = serde_json::from_slice(&bytes)
        && version != FORMAT_VERSION
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "{} is format {version}, and this chainz reads format {FORMAT_VERSION}; left as it is",
                path.display()
            ),
        ));
    }
    let Ok(file) = serde_json::from_slice::<FileFormat>(&bytes) else {
        return Ok(None);
    };
    let mut entries = BTreeMap::new();
    for fe in file.endpoints {
        let mut samples: VecDeque<HealthSample> = fe.samples.into();
        while samples.len() > HealthStore::CAPACITY {
            samples.pop_front();
        }
        entries.insert(
            fe.key,
            Entry {
                samples,
                capabilities: fe.capabilities,
            },
        );
    }
    Ok(Some(entries))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(chain_id: u64, name: &str) -> EndpointId<'_> {
        EndpointId::new(chain_id, name, "https://rpc.example/")
    }

    fn sample(at_ms: u64, latency_ms: u32, ok: bool) -> HealthSample {
        HealthSample {
            at_ms,
            latency_ms,
            head: ok.then_some(100),
            error: (!ok).then_some(ErrorClass::Timeout),
        }
    }

    #[test]
    fn ring_buffer_evicts_oldest() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = HealthStore::load(dir.path()).unwrap();
        for i in 0..100 {
            store.record(id(1, "a"), sample(i, 10, true));
        }
        let s = store.samples(id(1, "a"));
        assert_eq!(s.len(), HealthStore::CAPACITY);
        assert_eq!(s.first().unwrap().at_ms, 36);
        assert_eq!(store.latest(id(1, "a")).unwrap().at_ms, 99);
        assert!(store.samples(id(2, "a")).is_empty());
        assert!(store.latest(id(1, "b")).is_none());
    }

    #[test]
    fn empty_and_new() {
        let mut empty = HealthStore::empty();
        empty.record(id(1, "a"), sample(1, 5, true));
        assert_eq!(empty.samples(id(1, "a")).len(), 1);
        assert!(empty.save().is_err(), "nowhere to save");

        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("state");
        let mut store = HealthStore::new(&dir);
        store.record(id(1, "a"), sample(1, 5, true));
        store.save().unwrap();
        let loaded = HealthStore::load(&dir).unwrap();
        assert_eq!(loaded.samples(id(1, "a")), vec![sample(1, 5, true)]);
        assert_eq!(HealthStore::path(&dir), dir.join("health.json"));
    }

    #[test]
    fn save_load_roundtrip_with_modes() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("state");
        let mut store = HealthStore::load(&dir).unwrap();
        store.record(id(1, "a"), sample(1, 5, true));
        let caps = Capabilities {
            archive: Some(true),
            probed_at: Some(7),
            ..Default::default()
        };
        store.set_capabilities(id(1, "a"), caps.clone());
        store.save().unwrap();
        store.save().unwrap(); // idempotent

        let loaded = HealthStore::load(&dir).unwrap();
        assert_eq!(loaded.samples(id(1, "a")), vec![sample(1, 5, true)]);
        assert_eq!(loaded.capabilities(id(1, "a")), Some(&caps));

        use std::os::unix::fs::PermissionsExt;
        let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&dir.join(FILE_NAME)), 0o600);
        assert_eq!(mode(&dir), 0o700);
    }

    #[test]
    fn a_corrupt_file_is_reported_and_moved_aside_not_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join(FILE_NAME), b"{not json").unwrap();
        let err = HealthStore::load(dir.path()).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(err.to_string().contains(CORRUPT_NAME), "{err}");
        assert_eq!(
            fs::read(dir.path().join(CORRUPT_NAME)).unwrap(),
            b"{not json"
        );
        let mut store = HealthStore::new(dir.path());
        store.record(id(1, "a"), sample(1, 5, true));
        store.save().unwrap();
        assert_eq!(
            HealthStore::load(dir.path())
                .unwrap()
                .samples(id(1, "a"))
                .len(),
            1
        );

        // Corrupted behind a running store's back: saving moves it aside too.
        fs::write(dir.path().join(FILE_NAME), b"[]").unwrap();
        store.save().unwrap();
        assert_eq!(fs::read(dir.path().join(CORRUPT_NAME)).unwrap(), b"[]");
        assert_eq!(
            HealthStore::load(dir.path())
                .unwrap()
                .samples(id(1, "a"))
                .len(),
            1
        );
    }

    #[test]
    fn concurrent_stores_merge_without_losing_samples() {
        let dir = tempfile::tempdir().unwrap();
        let mut a = HealthStore::load(dir.path()).unwrap();
        let mut b = HealthStore::load(dir.path()).unwrap();
        a.record(id(1, "x"), sample(1, 10, true));
        a.record(id(1, "x"), sample(3, 30, true));
        b.record(id(1, "x"), sample(2, 20, true));
        b.record(id(10, "y"), sample(4, 40, false));
        a.set_capabilities(
            id(1, "x"),
            Capabilities {
                probed_at: Some(5),
                ..Default::default()
            },
        );
        b.set_capabilities(
            id(1, "x"),
            Capabilities {
                probed_at: Some(1),
                archive: Some(true),
                ..Default::default()
            },
        );
        a.save().unwrap();
        b.save().unwrap();

        let merged = HealthStore::load(dir.path()).unwrap();
        let at: Vec<u64> = merged.samples(id(1, "x")).iter().map(|s| s.at_ms).collect();
        assert_eq!(at, vec![1, 2, 3]);
        assert_eq!(merged.samples(id(10, "y")).len(), 1);
        // Newer capabilities (a's, probed_at 5) win over b's older ones.
        assert_eq!(merged.capabilities(id(1, "x")).unwrap().probed_at, Some(5));
    }

    #[test]
    fn merge_trims_to_capacity() {
        let dir = tempfile::tempdir().unwrap();
        let mut a = HealthStore::load(dir.path()).unwrap();
        let mut b = HealthStore::load(dir.path()).unwrap();
        for i in 0..50 {
            a.record(id(1, "x"), sample(i * 2, 1, true));
            b.record(id(1, "x"), sample(i * 2 + 1, 1, true));
        }
        a.save().unwrap();
        b.save().unwrap();
        let s = HealthStore::load(dir.path()).unwrap().samples(id(1, "x"));
        assert_eq!(s.len(), HealthStore::CAPACITY);
        assert_eq!(s.first().unwrap().at_ms, 36);
        assert_eq!(s.last().unwrap().at_ms, 99);
    }

    /// A name moved to another URL, or two chains sharing an ID that both
    /// have an endpoint of that name (a fork and its parent).
    #[test]
    fn each_url_behind_a_name_has_its_own_history() {
        let dir = tempfile::tempdir().unwrap();
        let old = EndpointId::new(1, "a", "https://old.example/");
        let new = EndpointId::new(1, "a", "https://new.example/");
        let archive = Capabilities {
            archive: Some(true),
            probed_at: Some(1),
            ..Default::default()
        };
        // Loaded before the other process writes, and saved after it.
        let mut running = HealthStore::load(dir.path()).unwrap();
        running.record(old, sample(1, 5, true));
        running.set_capabilities(old, archive);
        running.save().unwrap();

        let mut other = HealthStore::load(dir.path()).unwrap();
        assert!(other.capabilities(new).is_none());
        assert!(other.samples(new).is_empty());
        other.record(new, sample(2, 7, true));
        other.save().unwrap();
        running.record(id(10, "b"), sample(3, 5, true));
        running.save().unwrap();

        let saved = HealthStore::load(dir.path()).unwrap();
        assert_eq!(saved.samples(new), vec![sample(2, 7, true)]);
        assert!(saved.capabilities(new).is_none());
        assert_eq!(saved.samples(old), vec![sample(1, 5, true)]);
        assert!(saved.capabilities(old).is_some());
        assert!(
            !fs::read_to_string(dir.path().join(FILE_NAME))
                .unwrap()
                .contains("example")
        );
    }

    #[test]
    fn histories_of_urls_long_gone_are_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = HealthStore::load(dir.path()).unwrap();
        let urls: Vec<String> = (0..20).map(|n| format!("https://{n}.example/")).collect();
        for (at, url) in (1..).zip(&urls) {
            store.record(EndpointId::new(1, "a", url), sample(at, 5, true));
        }
        store.record(id(1, "b"), sample(1, 5, true));
        store.save().unwrap();
        let saved = HealthStore::load(dir.path()).unwrap();
        let kept = |url: &String| saved.latest(EndpointId::new(1, "a", url)).is_some();
        assert!(kept(&urls[19]));
        assert!(!kept(&urls[0]));
        assert!(saved.latest(id(1, "b")).is_some());
    }

    #[test]
    fn a_history_without_a_url_goes_to_the_first_one_recorded() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join(FILE_NAME),
            r#"{"version":1,"endpoints":[{"chain_id":1,"endpoint":"a","samples":[{"at_ms":1,"latency_ms":5,"head":100,"error":null}]}]}"#,
        )
        .unwrap();
        let store = HealthStore::load(dir.path()).unwrap();
        assert_eq!(store.samples(id(1, "a")), vec![sample(1, 5, true)]);
        // The first probe of a URL carries it on; another URL never sees it,
        // whoever saves next.
        let stale = store.clone();
        let mut store = store;
        store.record(id(1, "a"), sample(2, 6, true));
        store.save().unwrap();
        stale.save().unwrap();
        let other = EndpointId::new(1, "a", "https://other.example");
        assert!(store.samples(other).is_empty());
        let saved = HealthStore::load(dir.path()).unwrap();
        assert_eq!(saved.samples(id(1, "a")).len(), 2);
        assert!(saved.samples(other).is_empty());
    }

    #[test]
    fn another_format_version_is_never_moved_aside_or_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let newer = br#"{"version":2,"endpoints":{"something":"else"}}"#;
        fs::write(dir.path().join(FILE_NAME), newer).unwrap();
        let err = HealthStore::load(dir.path()).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(err.to_string().contains("format 2"), "{err}");
        let mut store = HealthStore::new(dir.path());
        store.record(id(1, "a"), sample(1, 5, true));
        assert!(store.save().is_err());
        assert_eq!(fs::read(dir.path().join(FILE_NAME)).unwrap(), newer);
        assert!(!dir.path().join(CORRUPT_NAME).exists());
    }
}
