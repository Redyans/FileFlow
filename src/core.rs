use crate::Control;
use serde::{Deserialize, Serialize};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

#[cfg(windows)]
mod acl;
#[cfg(windows)]
mod fast_path;
mod filter;
pub(crate) mod paths;
mod planning;
mod renames;
mod transfer;
pub(crate) mod walk;
pub(crate) use filter::FilterMatcher;
pub use filter::FilterRules;
use paths::*;
pub(crate) use planning::build_changed_plan;
pub use planning::build_plan_cancelable;
pub(crate) use planning::build_retry_plan;
pub use transfer::execute_plan;

const TRASH: &str = ".FileFlowTrash";
const PARTS: &str = ".FileFlowParts";
const BUFFER: usize = 1024 * 1024;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum JobMode {
    #[default]
    #[serde(alias = "Backup")]
    Backup,
    #[serde(alias = "Full")]
    Full,
    #[serde(alias = "Mirror")]
    Mirror,
    #[serde(alias = "TwoWay", alias = "two_way", alias = "two-way")]
    TwoWay,
}

impl JobMode {
    pub fn label(self) -> &'static str {
        match self {
            Self::Backup => "增量备份",
            Self::Full => "完整备份",
            Self::Mirror => "镜像同步",
            Self::TwoWay => "双向同步",
        }
    }
}
#[derive(Clone, Debug)]
struct Snapshot {
    size: u64,
    modified: SystemTime,
    // Only jobs that need a content comparison incur the extra allocation.
    digest: Option<Box<blake3::Hash>>,
}

impl Snapshot {
    fn new(meta: &fs::Metadata) -> io::Result<Self> {
        if !meta.is_file() || is_link(meta) {
            return Err(invalid("需要普通文件，已拒绝符号链接或目录联接"));
        }
        Ok(Self {
            size: meta.len(),
            modified: meta.modified()?,
            digest: None,
        })
    }

    fn check(&self, meta: &fs::Metadata) -> io::Result<()> {
        if meta.is_file()
            && !is_link(meta)
            && meta.len() == self.size
            && meta.modified()? == self.modified
        {
            Ok(())
        } else {
            Err(stale())
        }
    }
}

#[derive(Clone, Debug)]
pub struct FileEntry {
    relative: PathBuf,
    file: Snapshot,
    previous: Option<Snapshot>,
}

#[derive(Clone, Debug)]
pub enum Operation {
    Copy(FileEntry),
    CopyBack(FileEntry),
    Delete(FileEntry),
}

impl Operation {
    fn entry(&self) -> &FileEntry {
        match self {
            Self::Copy(entry) | Self::CopyBack(entry) | Self::Delete(entry) => entry,
        }
    }

    pub fn relative(&self) -> &Path {
        &self.entry().relative
    }

    pub fn size(&self) -> u64 {
        self.entry().file.size
    }

    pub fn label(&self) -> &'static str {
        match self {
            Self::Copy(e) if e.previous.is_some() => "替换目标",
            Self::CopyBack(e) if e.previous.is_some() => "替换源文件",
            Self::Copy(_) => "复制到目标",
            Self::CopyBack(_) => "复制到源",
            Self::Delete(_) => "移入隔离区",
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct Plan {
    pub(crate) retry: bool,
    pub operations: Vec<Operation>,
    pub source_files: usize,
    pub target_files: usize,
    pub total_bytes: u64,
    pub skipped_files: usize,
    pub conflicts: Vec<PathBuf>,
    choices: Vec<(Snapshot, Snapshot)>,
    source: PathBuf,
    target: PathBuf,
    verify: bool,
    overwrites: usize,
    quarantine: usize,
    // Keep only matched operation indices, not a second path per file.
    rename_pairs: std::collections::BTreeMap<usize, usize>,
    mirror_source: Option<(FilterRules, blake3::Hash)>,
}

impl Plan {
    pub fn rename_count(&self) -> usize {
        self.rename_pairs.len() / 2
    }

    pub fn operation_label(&self, index: usize) -> &'static str {
        let op = &self.operations[index];
        if self.rename_pairs.contains_key(&index) {
            match op {
                Operation::Copy(_) => "改名或移动",
                Operation::Delete(_) => "隔离旧路径",
                _ => op.label(),
            }
        } else {
            op.label()
        }
    }

    pub fn quarantine_count(&self) -> usize {
        self.quarantine
    }

    pub fn overwrite_count(&self) -> usize {
        self.overwrites
    }

    fn push(&mut self, op: Operation) {
        if matches!(op, Operation::Delete(_)) {
            self.quarantine += 1;
        } else {
            self.total_bytes = self.total_bytes.saturating_add(op.size());
            self.overwrites += usize::from(op.entry().previous.is_some());
        }
        self.operations.push(op);
    }

    pub fn resolve(&mut self, index: usize, to_target: bool) {
        if index >= self.conflicts.len() {
            return;
        }
        let relative = self.conflicts.swap_remove(index);
        let (left, right) = self.choices.swap_remove(index);
        let (file, previous) = if to_target {
            (left, right)
        } else {
            (right, left)
        };
        let entry = FileEntry {
            relative,
            file,
            previous: Some(previous),
        };
        self.push(if to_target {
            Operation::Copy(entry)
        } else {
            Operation::CopyBack(entry)
        });
    }
}

fn stale() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "文件与预览不一致，请重新预览")
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message.into())
}

fn digest(file: &mut File, buffer: &mut [u8], ctrl: &Control) -> io::Result<blake3::Hash> {
    let mut hasher = blake3::Hasher::new();
    loop {
        ctrl.check()?;
        let n = file.read(buffer)?;
        if n == 0 {
            return Ok(hasher.finalize());
        }
        hasher.update(&buffer[..n]);
    }
}
pub fn format_bytes(value: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut amount = value as f64;
    let mut index = 0;
    while amount >= 1024.0 && index < UNITS.len() - 1 {
        amount /= 1024.0;
        index += 1;
    }
    if index == 0 {
        format!("{} {}", value, UNITS[index])
    } else {
        format!("{amount:.1} {}", UNITS[index])
    }
}

pub fn format_duration(seconds: f64) -> String {
    if !seconds.is_finite() || seconds <= 0.0 {
        return "—".to_string();
    }
    let seconds = seconds.round() as u64;
    if seconds < 60 {
        format!("{} 秒", seconds)
    } else if seconds < 3600 {
        format!("{} 分 {} 秒", seconds / 60, seconds % 60)
    } else {
        format!("{} 小时 {} 分", seconds / 3600, (seconds % 3600) / 60)
    }
}

pub fn now_stamp() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or(Duration::ZERO)
        .as_millis()
}

#[cfg(test)]
mod tests;
