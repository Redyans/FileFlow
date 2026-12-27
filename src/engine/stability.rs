//! Probe only bounded watch candidates. Do not hold file handles during a wait.
//! Publication still verifies snapshots and takes its own deny-write handle.
use super::*;
use std::{
    io,
    path::PathBuf,
    time::{Duration, SystemTime},
};

const SAMPLE: Duration = Duration::from_millis(150);
const TIMEOUT: Duration = Duration::from_secs(30);

fn probe(
    root: &Path,
    file: bool,
    list: &[PathBuf],
    c: &Control,
) -> io::Result<Vec<(usize, u64, SystemTime)>> {
    let mut snapshots = Vec::new();
    for (i, rel) in list.iter().enumerate() {
        c.check()?;
        let name = if file {
            root.to_owned()
        } else {
            match paths::checked_path(root, rel, false) {
                Ok(path) => path,
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e),
            }
        };
        let Some(meta) = paths::metadata(&name)? else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let handle = paths::open_read(&name)?;
        let meta = handle.metadata()?;
        snapshots.push((i, meta.len(), meta.modified()?));
    }
    Ok(snapshots)
}

pub(super) fn wait(job: &Job, observed: &[PathBuf], c: &Control) -> Res<()> {
    if observed.is_empty() && !job.source.file {
        return Ok(());
    }
    let rules = FilterRules::from_text(&job.include, &job.excludes());
    let list = if job.source.file {
        vec![PathBuf::new()]
    } else {
        observed
            .iter()
            .filter(|p| {
                !paths::reserved(p) && !job.skips_lock(&p.to_string_lossy()) && rules.allows(p)
            })
            .cloned()
            .collect()
    };
    if list.is_empty() {
        return Ok(());
    }
    let root = paths::root(Path::new(&job.source.path)).map_err(err)?;
    c.set_wait("正在等待源文件写入完成");
    let result = (|| {
        let mut previous = None;
        let mut waited = Duration::ZERO;
        loop {
            c.check().map_err(err)?;
            match probe(&root, job.source.file, &list, c) {
                Ok(s) if previous.as_ref() == Some(&s) || (s.is_empty() && previous.is_none()) => {
                    return Ok(())
                }
                Ok(s) => previous = Some(s),
                Err(e) if crate::control::locked(&e) || e.kind() == io::ErrorKind::NotFound => {
                    previous = None
                }
                Err(e) => return Err(format!("无法检查源文件写入状态，已停止自动任务。{e}")),
            }
            if waited >= TIMEOUT {
                return Err(
                    "源文件仍在写入或被占用，本次同步已停止。请在保存完成后按 F5 重新预览。".into(),
                );
            }
            for _ in 0..5 {
                c.check().map_err(err)?;
                thread::sleep(SAMPLE / 5);
            }
            waited += SAMPLE;
        }
    })();
    c.set_wait("");
    result
}
