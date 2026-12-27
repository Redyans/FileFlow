//! 百度双向预览的可丢弃加速数据。文件清单、冲突决策和执行审批仍由 cloud 处理。
use super::{paths, Client, Control, Entry, Path, PathBuf, Res};
use crate::store::{atomic, err};
use std::{
    collections::HashMap,
    io::{self, Read},
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex, Weak,
    },
};

const FILE: &str = "baidu-verified.bin";
const MAGIC: &[u8; 8] = b"FFBVER01";
const LIMIT: usize = 250_000;
const MAX_BYTES: usize = MAGIC.len() + 64 * LIMIT + 32;
type Digest = [u8; 32];
type Records = HashMap<Digest, Digest>;

// 变长字段均带长度。账号、应用、两侧精确路径和完整云端版本共同限定一次核对。
fn field(h: &mut blake3::Hasher, bytes: &[u8]) {
    h.update(&(bytes.len() as u64).to_le_bytes());
    h.update(bytes);
}

fn scope(account: u64, id: &str, app: &str) -> Option<Digest> {
    if account == 0 || id.trim().is_empty() || app.trim().is_empty() {
        return None;
    }
    let mut h = blake3::Hasher::new();
    h.update(MAGIC);
    h.update(&account.to_le_bytes());
    field(&mut h, id.as_bytes());
    field(&mut h, app.as_bytes());
    Some(*h.finalize().as_bytes())
}

fn key(scope: &Digest, entry: &Entry, local: &Path) -> Option<Digest> {
    if entry.is_dir
        || entry.id == 0
        || entry.size == 0
        || entry.modified == 0
        || entry.md5.trim().is_empty()
        || entry.path.is_empty()
    {
        return None;
    }
    let mut h = blake3::Hasher::new_keyed(scope);
    h.update(&entry.id.to_le_bytes());
    h.update(&entry.size.to_le_bytes());
    h.update(&entry.modified.to_le_bytes());
    field(&mut h, entry.md5.as_bytes());
    field(&mut h, entry.path.as_bytes());
    field(&mut h, local.as_os_str().as_encoded_bytes());
    Some(*h.finalize().as_bytes())
}

fn proof(key: &Digest, hash: blake3::Hash) -> Digest {
    *blake3::keyed_hash(key, hash.as_bytes()).as_bytes()
}

fn load(path: &Path) -> Option<Records> {
    let mut file = paths::open_read(path).ok()?;
    let len = usize::try_from(file.metadata().ok()?.len()).ok()?;
    let header = MAGIC.len();
    if !(header + 32..=MAX_BYTES).contains(&len) || (len - header - 32) % 64 != 0 {
        return None;
    }
    let mut data = vec![0; len];
    file.read_exact(&mut data).ok()?;
    let (body, checksum) = data.split_at(len - 32);
    if file.read(&mut [0]).ok()? != 0
        || !body.starts_with(MAGIC)
        || blake3::hash(body).as_bytes() != checksum
    {
        return None;
    }
    let mut records = Records::with_capacity((body.len() - header) / 64);
    for pair in body[header..].chunks_exact(64) {
        let k = pair[..32].try_into().ok()?;
        let v = pair[32..].try_into().ok()?;
        if records.insert(k, v).is_some() {
            return None;
        }
    }
    Some(records)
}

struct Index {
    records: Records,
    dirty: bool,
}

impl Index {
    // 同一数据目录的并行预览复用一个索引，最后一个任务结束后释放内存。
    fn shared(path: &Path) -> Arc<Mutex<Self>> {
        static OPEN: Mutex<Vec<(PathBuf, Weak<Mutex<Index>>)>> = Mutex::new(Vec::new());
        let mut open = OPEN.lock().unwrap_or_else(|e| e.into_inner());
        open.retain(|(_, index)| index.strong_count() > 0);
        if let Some(index) = open
            .iter()
            .find(|(p, _)| p == path)
            .and_then(|(_, v)| v.upgrade())
        {
            return index;
        }
        let index = Arc::new(Mutex::new(Self {
            records: load(path).unwrap_or_default(),
            dirty: false,
        }));
        open.push((path.to_owned(), Arc::downgrade(&index)));
        index
    }

    fn set(&mut self, k: Digest, v: Option<Digest>) {
        let Some(v) = v else {
            self.dirty |= self.records.remove(&k).is_some();
            return;
        };
        if self.records.len() >= LIMIT && !self.records.contains_key(&k) {
            // 批量淘汰八分之一，避免达到上限后每次插入都遍历整表。
            let mut retain = LIMIT - LIMIT / 8;
            self.records.retain(|_, _| {
                let keep = retain > 0;
                retain = retain.saturating_sub(1);
                keep
            });
        }
        self.dirty |= self.records.insert(k, v) != Some(v);
    }

    fn save(&mut self, path: &Path) {
        if !self.dirty {
            return;
        }
        let mut data = Vec::with_capacity(MAGIC.len() + self.records.len() * 64 + 32);
        data.extend_from_slice(MAGIC);
        for (k, v) in &self.records {
            data.extend_from_slice(k);
            data.extend_from_slice(v);
        }
        let checksum = blake3::hash(&data);
        data.extend_from_slice(checksum.as_bytes());
        if atomic(path, &data).is_ok() {
            self.dirty = false;
        }
    }
}

fn matches_local(
    path: &Path,
    size: u64,
    key: &Digest,
    expected: Digest,
    ctrl: &Control,
) -> io::Result<bool> {
    // Windows 禁止并发写删。必须读取全部内容，不能以本地时间戳和大小替代摘要。
    let mut file = paths::open_read(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() || meta.len() != size {
        return Ok(false);
    }
    let mut h = blake3::Hasher::new();
    let mut buf = vec![0; size.min(256 * 1024) as usize];
    let mut left = size;
    while left != 0 {
        ctrl.check()?;
        let n = left.min(buf.len() as u64) as usize;
        file.read_exact(&mut buf[..n])?;
        ctrl.pace_local(n as u64)?;
        h.update(&buf[..n]);
        left -= n as u64;
    }
    ctrl.check()?;
    Ok(file.read(&mut [0])? == 0 && proof(key, h.finalize()) == expected)
}

pub(super) struct Cache<'a> {
    client: &'a Client,
    scope: Option<Digest>,
    path: PathBuf,
    index: Arc<Mutex<Index>>,
    hits: AtomicUsize,
}

impl<'a> Cache<'a> {
    pub(super) fn open(dir: &Path, account: u64, client: &'a Client) -> Self {
        let auth = client.credentials();
        let path = dir.join(FILE);
        Self {
            client,
            scope: scope(account, &auth.client_id, &auth.app_name),
            index: Index::shared(&path),
            path,
            hits: AtomicUsize::new(0),
        }
    }

    pub(super) fn hits(&self) -> usize {
        self.hits.load(Ordering::Relaxed)
    }

    pub(super) fn compare(
        &self,
        entry: &Entry,
        local: &Path,
        deep: bool,
        ctrl: &Control,
    ) -> Res<bool> {
        ctrl.check().map_err(err)?;
        let Some(k) = self.scope.as_ref().and_then(|s| key(s, entry, local)) else {
            return self.client.compare(entry, local, ctrl);
        };
        if !deep {
            let existing = self
                .index
                .lock()
                .ok()
                .and_then(|i| i.records.get(&k).copied());
            if let Some(v) = existing {
                if matches_local(local, entry.size, &k, v, ctrl).unwrap_or(false) {
                    ctrl.check().map_err(err)?;
                    self.hits.fetch_add(1, Ordering::Relaxed);
                    return Ok(true);
                }
                ctrl.check().map_err(err)?;
            }
        }
        // 未命中和深度校验都由下载比较本身计算摘要，避免两次打开文件导致的错配。
        let result = self.client.compare_content(entry, local, ctrl, true);
        let value = match &result {
            Ok((true, Some(hash))) => Some(proof(&k, *hash)),
            _ => None,
        };
        if let Ok(mut index) = self.index.lock() {
            index.set(k, value);
        }
        result.map(|(equal, _)| equal)
    }
}

impl Drop for Cache<'_> {
    fn drop(&mut self) {
        if let Ok(mut index) = self.index.lock() {
            index.save(&self.path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn identity_requires_account_app_exact_paths_and_complete_version() {
        let entry = Entry {
            id: 8,
            modified: 13,
            size: 21,
            path: "/apps/工具/A".into(),
            md5: "token".into(),
            is_dir: false,
        };
        let local = Path::new("D:/盘/A");
        let s = scope(1, "id", "工具").unwrap();
        let k = key(&s, &entry, local).unwrap();
        assert!(scope(0, "id", "工具").is_none());
        assert!(scope(1, "", "工具").is_none());
        assert!(scope(1, "id", "  ").is_none());
        for other in [
            scope(2, "id", "工具"),
            scope(1, "other", "工具"),
            scope(1, "id", "其他"),
        ] {
            assert_ne!(key(&other.unwrap(), &entry, local), Some(k));
        }
        assert_ne!(key(&s, &entry, Path::new("D:/盘/a")), Some(k));
        for changed in [
            Entry {
                id: 9,
                ..entry.clone()
            },
            Entry {
                size: 22,
                ..entry.clone()
            },
            Entry {
                modified: 14,
                ..entry.clone()
            },
            Entry {
                md5: "other".into(),
                ..entry.clone()
            },
            Entry {
                path: "/apps/工具/a".into(),
                ..entry.clone()
            },
        ] {
            assert_ne!(key(&s, &changed, local), Some(k));
        }
        for unknown in [
            Entry {
                id: 0,
                ..entry.clone()
            },
            Entry {
                modified: 0,
                ..entry.clone()
            },
            Entry {
                md5: " ".into(),
                ..entry.clone()
            },
            Entry {
                is_dir: true,
                ..entry.clone()
            },
        ] {
            assert!(key(&s, &unknown, local).is_none());
        }
    }

    #[test]
    fn shared_index_roundtrip_rejects_damage_oversize_and_cancelled_reads() {
        let dir =
            std::env::temp_dir().join(format!("FileFlow 校验 {:x}", getrandom::u64().unwrap()));
        fs::create_dir(&dir).unwrap();
        let path = dir.join(FILE);
        let a = Index::shared(&path);
        let b = Index::shared(&path);
        assert!(Arc::ptr_eq(&a, &b));
        a.lock().unwrap().set([1; 32], Some([2; 32]));
        b.lock().unwrap().set([3; 32], Some([4; 32]));
        b.lock().unwrap().save(&path);
        let records = load(&path).unwrap();
        assert_eq!(records.len(), 2);
        assert_eq!(records[&[1; 32]], [2; 32]);
        a.lock().unwrap().set([1; 32], None);
        a.lock().unwrap().save(&path);
        assert_eq!(load(&path).unwrap().len(), 1);
        let mut bytes = fs::read(&path).unwrap();
        let ctrl = Control::default();
        ctrl.cancel();
        assert!(matches_local(&path, bytes.len() as u64, &[1; 32], [2; 32], &ctrl).is_err());
        bytes[12] ^= 1;
        fs::write(&path, &bytes).unwrap();
        assert!(load(&path).is_none());
        fs::write(&path, &bytes[..12]).unwrap();
        assert!(load(&path).is_none());
        fs::File::create(&path)
            .unwrap()
            .set_len(MAX_BYTES as u64 + 64)
            .unwrap();
        assert!(load(&path).is_none());
        fs::remove_file(path).unwrap();
        fs::remove_dir(dir).unwrap();
    }
}
