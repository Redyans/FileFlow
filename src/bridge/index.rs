//! A bounded cache of opaque equal-file fingerprints. No paths or credentials.
use super::*;
use serde::{Deserialize, Serialize};

#[derive(Default, Serialize, Deserialize)]
struct Index {
    schema_version: u8,
    entries: Vec<String>,
}

const LIMIT: usize = 250_000;
pub(super) struct Cache {
    path: PathBuf,
    key: [u8; 32],
    entries: Vec<String>,
}
impl Cache {
    pub fn new(client: &Client, job: &Job) -> Self {
        let mut h = blake3::Hasher::new_keyed(blake3::hash(client.password.as_bytes()).as_bytes());
        let origin = crate::snapshot::live_path(Path::new(&job.source));
        h.update(origin.to_string_lossy().as_bytes())
            .update(&[0])
            .update(job.target.as_bytes());
        let path = client
            .config
            .with_file_name(format!("pairs-{}.json", &h.finalize().to_hex()[..24]));
        // A replaced account, an OAuth renewal or a changed encrypted config
        // invalidates prior metadata comparisons. Never deserialize a huge cache.
        if let Ok(f) = fs::File::open(&client.config) {
            let _ = h.update_reader(f);
        }
        let key = *h.finalize().as_bytes();
        let entries = if !job.verify
            && matches!(job.mode, JobMode::Backup | JobMode::Mirror)
            && fs::metadata(&path).is_ok_and(|m| m.len() <= 16 * 1024 * 1024)
        {
            fs::read(&path)
                .ok()
                .and_then(|b| serde_json::from_slice::<Index>(&b).ok())
                .filter(|i| i.schema_version == 1 && i.entries.len() <= LIMIT)
                .map(|i| i.entries)
                .unwrap_or_default()
        } else {
            vec![]
        };
        Self { path, key, entries }
    }
    fn fingerprint(&self, p: &Pair) -> String {
        let mut h = blake3::Hasher::new_keyed(&self.key);
        h.update(p.name.as_bytes());
        for (n, t) in p.files.iter().flatten() {
            h.update(&[0]).update(&n.to_le_bytes()).update(t.as_bytes());
        }
        h.finalize().to_hex()[..40].to_string()
    }
    pub fn matches(&self, p: &Pair) -> bool {
        !self.entries.is_empty() && self.entries.binary_search(&self.fingerprint(p)).is_ok()
    }
    pub fn save(&self, tree: &Tree) {
        let mut entries: Vec<_> = tree
            .values()
            .filter(|p| matches!(&p.files,[Some((a,_)),Some((b,_))] if a==b))
            .take(LIMIT)
            .map(|p| self.fingerprint(p))
            .collect();
        entries.sort_unstable();
        if let Ok(bytes) = serde_json::to_vec(&Index {
            schema_version: 1,
            entries,
        }) {
            let _ = crate::store::atomic(&self.path, &bytes);
        }
    }
}
