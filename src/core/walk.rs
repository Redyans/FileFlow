//! Enumerate independent directories in bounded batches. One coordinator
//! owns the plan and decides which directories are safe to descend into.
use super::*;
use std::sync::{mpsc, Mutex};

const BATCH: usize = 128;
type Item = (PathBuf, fs::Metadata);
enum Message {
    Batch(Vec<Item>),
    Done(io::Result<()>),
}

fn read(
    root: &Path,
    dir: &Path,
    stage: Option<&str>,
    ctrl: &Control,
    mut emit: impl FnMut(Item) -> io::Result<()>,
) -> io::Result<()> {
    ctrl.check()?;
    if let Some(stage) = stage {
        ctrl.preview_stage(
            stage,
            dir.to_str().filter(|s| !s.is_empty()).unwrap_or("根目录"),
        );
    }
    let base = root.join(dir);
    check_dir(&base, false)?;
    for entry in fs::read_dir(base)? {
        ctrl.check()?;
        let entry = entry?;
        let leaf = entry.file_name();
        // A DirEntry is one component, and we never enqueue a reserved parent.
        if leaf.eq_ignore_ascii_case(TRASH) || leaf.eq_ignore_ascii_case(PARTS) {
            continue;
        }
        let meta = crate::snapshot::entry_metadata(&entry)?;
        let relative = if dir.as_os_str().is_empty() {
            PathBuf::from(leaf)
        } else {
            let mut path = PathBuf::with_capacity(dir.as_os_str().len() + leaf.len() + 1);
            path.push(dir);
            path.push(leaf);
            path
        };
        emit((relative, meta))?;
    }
    Ok(())
}

pub(crate) fn tree<E>(
    root: &Path,
    ctrl: &Control,
    stage: Option<&str>,
    map: impl Fn(io::Error) -> E,
    mut visit: impl FnMut(PathBuf, &fs::Metadata) -> Result<bool, E>,
) -> Result<(), E> {
    let lanes = ctrl.worker_cap(4);
    let mut stack = vec![PathBuf::new()];
    let mut accept = |(path, meta): Item, stack: &mut Vec<PathBuf>| {
        let child = (meta.is_dir() && !is_link(&meta)).then(|| path.clone());
        if visit(path, &meta)? {
            if let Some(path) = child {
                stack.push(path);
            }
        }
        Ok::<_, E>(())
    };
    // Avoid thread and channel setup for flat trees and single-worker jobs.
    while lanes == 1 || stack.len() < 2 {
        let Some(dir) = stack.pop() else {
            return Ok(());
        };
        let mut failure = None;
        let result = read(root, &dir, stage, ctrl, |item| {
            accept(item, &mut stack).map_err(|e| {
                failure = Some(e);
                io::ErrorKind::Interrupted.into()
            })
        });
        if let Some(e) = failure {
            return Err(e);
        }
        result.map_err(&map)?;
    }
    let lanes = lanes.min(stack.len());
    let (send, tasks) = mpsc::sync_channel::<PathBuf>(lanes);
    let tasks = Mutex::new(tasks);
    let (post, messages) = mpsc::sync_channel(lanes);
    thread::scope(|scope| {
        // Drop both endpoints before joining even on early error/cancellation.
        let (send, messages) = (send, messages);
        for _ in 0..lanes {
            let post = post.clone();
            let tasks = &tasks;
            thread::Builder::new()
                .name("FileFlow-scan".into())
                .spawn_scoped(scope, move || {
                    ctrl.tune_worker();
                    loop {
                        let task = tasks.lock().unwrap().recv();
                        let Ok(dir) = task else { break };
                        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            let mut batch = Vec::new();
                            let flush = |batch: &mut Vec<Item>| {
                                post.send(Message::Batch(std::mem::take(batch)))
                                    .map_err(|_| io::Error::from(io::ErrorKind::Interrupted))
                            };
                            read(root, &dir, stage, ctrl, |item| {
                                if batch.is_empty() {
                                    batch.reserve_exact(BATCH);
                                }
                                batch.push(item);
                                if batch.len() == BATCH {
                                    flush(&mut batch)?;
                                }
                                Ok(())
                            })?;
                            if !batch.is_empty() {
                                flush(&mut batch)?;
                            }
                            Ok(())
                        }))
                        .unwrap_or_else(|_| Err(invalid("目录读取异常，请重新预览")));
                        if post.send(Message::Done(result)).is_err() {
                            break;
                        }
                    }
                })
                .map_err(&map)?;
        }
        drop(post);
        let stopped = || map(invalid("目录读取已停止，请重新预览"));
        let mut active = 0;
        while active != 0 || !stack.is_empty() {
            ctrl.check().map_err(&map)?;
            while active < lanes {
                let Some(dir) = stack.pop() else { break };
                send.send(dir).map_err(|_| stopped())?;
                active += 1;
            }
            match messages.recv().map_err(|_| stopped())? {
                Message::Batch(batch) => {
                    for item in batch {
                        ctrl.check().map_err(&map)?;
                        accept(item, &mut stack)?;
                    }
                }
                Message::Done(result) => {
                    result.map_err(&map)?;
                    active -= 1;
                }
            }
        }
        Ok(())
    })
}
