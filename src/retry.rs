//! A small, user-scoped list of files that failed in the last run.
//!
//! The list is only a retry candidate. Loading it never starts a transfer and
//! callers still need to re-preview the task before using it. Paths are kept
//! relative to the task root and the file is protected with the same Windows
//! user DPAPI as the connection vault.
use crate::{
    control::{MAX_FAILED_PATHS, MAX_FAILED_PATH_BYTES},
    core::paths,
    store::{atomic, err, Job, Kind, Res, Vault},
};
use serde::{Deserialize, Serialize};
use std::{fs, io::Read, path::Path};

const FILE: &str = "retry.dpapi";
const SCHEMA: u32 = 1;
const MAX_RECORDS: usize = 8;
// platform::protect accepts at most 4 MiB in either direction. Keep room for
// DPAPI framing and fixed JSON fields, evicting whole older jobs if necessary.
const MAX_FILE_BYTES: usize = 4 * 1024 * 1024;
const MAX_LIST_BYTES: usize = MAX_FILE_BYTES - 64 * 1024;

#[derive(Clone, Serialize, Deserialize)]
struct Record {
    job: String,
    account: u64,
    cloud: bool,
    paths: Vec<String>,
    updated: u64,
}

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Pending {
    schema_version: u32,
    records: Vec<Record>,
}
impl Default for Pending {
    fn default() -> Self {
        Self {
            schema_version: SCHEMA,
            records: Vec::new(),
        }
    }
}

/// Only concrete, relative, Windows-safe paths can become retry candidates.
pub(crate) fn valid_path(name: &str) -> bool {
    name.len() <= 32 * 1024
        && !name.chars().any(char::is_control)
        && !paths::reserved(Path::new(name))
        && name.split(['/', '\\']).all(|part| {
            !matches!(part, "" | "." | "..") && paths::check_name(part.as_ref()).is_ok()
        })
}

fn normalized_paths(paths: Vec<String>) -> Option<Vec<String>> {
    if paths.len() > MAX_FAILED_PATHS {
        return None;
    }
    let mut out = Vec::with_capacity(paths.len());
    let mut bytes = 0usize;
    for path in paths {
        if !valid_path(&path) {
            return None;
        }
        bytes = bytes.checked_add(path.len())?;
        if bytes > MAX_FAILED_PATH_BYTES {
            return None;
        }
        out.push(if path.contains('\\') {
            path.replace('\\', "/")
        } else {
            path
        });
    }
    out.sort_unstable();
    out.dedup();
    Some(out)
}

fn valid_record(record: Record) -> Option<Record> {
    if record.job.len() != 64
        || !record.job.bytes().all(|b| b.is_ascii_hexdigit())
        || record.cloud != (record.account != 0)
    {
        return None;
    }
    let paths = normalized_paths(record.paths)?;
    (!paths.is_empty()).then_some(Record { paths, ..record })
}

impl Pending {
    fn trim(&mut self) {
        self.records.truncate(MAX_RECORDS);
        // Validated paths cannot contain JSON escapes after normalization.
        // Charge two quotes and a comma per path, plus the reserved header.
        let mut bytes = 0;
        if let Some(i) = self.records.iter().position(|record| {
            bytes += record.paths.iter().map(|p| p.len() + 3).sum::<usize>();
            bytes > MAX_LIST_BYTES
        }) {
            self.records.truncate(i);
        }
    }

    /// Load local records and only cloud records belonging to the currently
    /// bound Baidu account. Damaged or stale records are discarded quietly.
    pub(crate) fn load(dir: &Path) -> Self {
        let file = match fs::File::open(dir.join(FILE)) {
            Ok(file) => file,
            Err(_) => return Self::default(),
        };
        let mut bytes = Vec::new();
        if file
            .take(MAX_FILE_BYTES as u64 + 1)
            .read_to_end(&mut bytes)
            .is_err()
            || bytes.len() > MAX_FILE_BYTES
        {
            return Self::default();
        }
        let plain = match crate::platform::protect(&bytes, false) {
            Ok(bytes) => bytes,
            Err(_) => return Self::default(),
        };
        let disk = match serde_json::from_slice::<Self>(&plain) {
            Ok(disk) if disk.schema_version == SCHEMA => disk,
            _ => return Self::default(),
        };
        let account = if disk.records.iter().any(|r| r.cloud) {
            Vault::load(dir).ok().map(|v| v.account).unwrap_or(0)
        } else {
            0
        };
        let mut records: Vec<_> = disk
            .records
            .into_iter()
            .filter_map(valid_record)
            .filter(|r| !r.cloud || account != 0 && r.account == account)
            .collect();
        records.sort_by_key(|r| std::cmp::Reverse(r.updated));
        let mut pending = Self {
            records,
            ..Self::default()
        };
        pending.trim();
        pending
    }

    pub(crate) fn save(&self, dir: &Path) -> Res<()> {
        if self.records.is_empty() {
            match fs::remove_file(dir.join(FILE)) {
                Ok(()) => return Ok(()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
                Err(e) => return Err(err(e)),
            }
        }
        let bytes = serde_json::to_vec(self).map_err(err)?;
        let protected = crate::platform::protect(&bytes, true)?;
        if protected.len() > MAX_FILE_BYTES {
            return Err("失败清单过大，无法保存，请完整预览".into());
        }
        atomic(&dir.join(FILE), &protected)
    }

    /// Replace a local task's candidate list. An over-limit batch is rejected
    /// as a whole so a retry can never silently omit failed files.
    pub(crate) fn set(&mut self, job: &Job, paths: Vec<String>) -> bool {
        if !paths.is_empty() && job.has(Kind::Baidu) {
            return false;
        }
        self.set_record(job, false, 0, paths)
    }

    pub(crate) fn set_cloud(&mut self, job: &Job, account: u64, paths: Vec<String>) -> bool {
        if !job.has(Kind::Baidu) || account == 0 {
            return false;
        }
        self.set_record(job, true, account, paths)
    }

    fn set_record(&mut self, job: &Job, cloud: bool, account: u64, paths: Vec<String>) -> bool {
        if !paths.is_empty() && !crate::engine::can_retry(job) {
            return false;
        }
        let Some(paths) = normalized_paths(paths) else {
            return false;
        };
        let key = job.signature();
        self.records.retain(|r| r.job != key);
        if paths.is_empty() {
            return true;
        }
        self.records.insert(
            0,
            Record {
                job: key,
                account,
                cloud,
                paths,
                updated: crate::core::now_stamp() as u64,
            },
        );
        self.trim();
        true
    }

    pub(crate) fn get(&self, job: &Job) -> Option<&[String]> {
        self.entry(job).map(|r| r.paths.as_slice())
    }

    pub(crate) fn account(&self, job: &Job) -> Option<u64> {
        self.entry(job).filter(|r| r.cloud).map(|r| r.account)
    }

    fn entry(&self, job: &Job) -> Option<&Record> {
        if self.records.is_empty() {
            return None;
        }
        let key = job.signature();
        self.records
            .iter()
            .find(|r| r.job == key && r.cloud == job.has(Kind::Baidu))
    }

    pub(crate) fn clear_cloud(&mut self) {
        self.records.retain(|r| !r.cloud);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{End, Job};
    use std::{fs, path::PathBuf};

    fn temp() -> PathBuf {
        let p = std::env::temp_dir().join(format!(
            "FileFlow 失败清单 {} {} {:?}",
            std::process::id(),
            crate::core::now_stamp(),
            std::thread::current().id()
        ));
        fs::create_dir(&p).unwrap();
        p
    }

    #[test]
    fn path_validation_rejects_escape_and_internal_files() {
        assert!(valid_path("Texture\\Cloud.exr"));
        assert!(!valid_path("../Cloud.exr"));
        assert!(!valid_path(".FileFlowTrash/a"));
        assert!(!valid_path("a/*.exr"));
        assert!(!valid_path("C:/Cloud.exr"));
        assert!(!valid_path("CON.txt"));
        assert!(!valid_path("COM¹.txt"));
        assert!(!valid_path("folder\\.fileflowparts\\part.bin"));
        assert!(!valid_path("bad\"name"));
        assert!(!valid_path("file.txt:ads"));
        assert!(!valid_path("a//b"));
    }

    #[test]
    fn local_records_round_trip_and_replace_as_a_batch() {
        let dir = temp();
        let job = Job {
            source: End::local("C:/source".into()),
            target: End::local("D:/target".into()),
            ..Default::default()
        };
        let mut pending = Pending::default();
        assert!(pending.set(&job, vec!["a.txt".into(), "a.txt".into()]));
        assert_eq!(pending.get(&job).unwrap(), ["a.txt"]);
        pending.save(&dir).unwrap();
        assert_eq!(Pending::load(&dir).get(&job).unwrap(), ["a.txt"]);
        assert!(!pending.set(&job, vec!["../bad".into()]));
        assert_eq!(pending.get(&job).unwrap(), ["a.txt"]);
        pending.save(&dir).unwrap();
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn baidu_retry_is_account_scoped_and_success_clears_only_the_job() {
        let dir = temp();
        let local = Job::default();
        let mut cloud = local.clone();
        cloud.target.kind = Kind::Baidu;
        let mut vault = Vault::default();
        vault.account = 123;
        vault.save(&dir).unwrap();
        let mut pending = Pending::default();
        assert!(pending.set(&local, vec!["local.txt".into()]));
        assert!(!pending.set(&cloud, vec!["unsafe.txt".into()]));
        assert!(!pending.set_cloud(&cloud, 0, vec!["unsafe.txt".into()]));
        assert!(pending.set_cloud(&cloud, 123, vec!["贴图\\cloud.exr".into(), "other".into()]));
        pending.save(&dir).unwrap();
        let mut pending = Pending::load(&dir);
        assert_eq!(pending.get(&cloud).unwrap(), ["other", "贴图/cloud.exr"]);
        assert!(pending.set_cloud(&cloud, 123, vec!["other".into()]));
        pending.save(&dir).unwrap();
        assert_eq!(Pending::load(&dir).get(&cloud).unwrap(), ["other"]);
        vault.account = 456;
        vault.save(&dir).unwrap();
        let reloaded = Pending::load(&dir);
        assert!(reloaded.get(&cloud).is_none());
        assert_eq!(reloaded.get(&local).unwrap(), ["local.txt"]);
        assert!(pending.set_cloud(&cloud, 456, vec!["new.txt".into()]));
        assert_eq!(pending.get(&cloud).unwrap(), ["new.txt"]);
        assert!(pending.set(&cloud, vec![]));
        pending.save(&dir).unwrap();
        assert!(Pending::load(&dir).get(&cloud).is_none());
        assert_eq!(pending.get(&local).unwrap(), ["local.txt"]);
        assert!(pending.set(&local, vec![]));
        pending.save(&dir).unwrap();
        assert!(!dir.join(FILE).exists());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn overflow_rejects_whole_batch_and_disk_limit_evicts_whole_old_job() {
        let first = Job::default();
        let mut second = first.clone();
        second.name.push('2');
        let mut pending = Pending::default();
        assert!(pending.set(&first, vec!["one.txt".into()]));
        assert!(!pending.set(&first, vec!["x".into(); MAX_FAILED_PATHS + 1]));
        assert!(!pending.set(&first, vec!["x".repeat(220); MAX_FAILED_PATHS]));
        assert_eq!(pending.get(&first).unwrap(), ["one.txt"]);
        let batch = || (0..MAX_FAILED_PATHS).map(|i| format!("{i:0207}")).collect();
        assert!(pending.set(&first, batch()));
        assert!(pending.set(&second, batch()));
        assert!(pending.get(&first).is_none());
        assert_eq!(pending.get(&second).unwrap().len(), MAX_FAILED_PATHS);
        let dir = temp();
        pending.save(&dir).unwrap();
        assert_eq!(
            Pending::load(&dir).get(&second).unwrap().len(),
            MAX_FAILED_PATHS
        );
        fs::remove_dir_all(dir).unwrap();
    }
}
