use super::*;
use std::io::SeekFrom;

const RESUME: u64 = 8 * 1024 * 1024;

pub fn execute_plan(plan: &Plan, workers: usize, ctrl: &Control) -> Result<(), String> {
    if !plan.conflicts.is_empty() || !plan.choices.is_empty() {
        return Err("请先为每个冲突选择方向".into());
    }
    ctrl.check().map_err(|e| e.to_string())?;
    if plan.operations.is_empty() {
        return Ok(());
    }
    let forward = plan
        .operations
        .iter()
        .any(|op| matches!(op, Operation::Copy(_)));
    let backward = plan
        .operations
        .iter()
        .any(|op| matches!(op, Operation::CopyBack(_)));
    let prepare = || -> io::Result<()> {
        if root(&plan.source)? != plan.source {
            return Err(stale());
        }
        check_dir(&plan.source, false)?;
        #[cfg(windows)]
        if ctrl.copy_acl() {
            acl::prepare_roots(&plan.source, &plan.target, ctrl)?;
        }
        prepare_root(&plan.target)?;
        if forward {
            check_dir(&plan.target.join(PARTS), true)?;
        }
        if backward {
            check_dir(&plan.source.join(PARTS), true)?;
        }
        Ok(())
    };
    prepare().map_err(|e| e.to_string())?;

    let job = Run {
        plan,
        ctrl,
        #[cfg(windows)]
        fast: [
            forward && fast_path::available(&plan.target),
            backward && fast_path::available(&plan.source),
        ],
        #[cfg(windows)]
        clone_blocks: plan.rename_count() > 0 && renames::block_clone_available(&plan.target),
        generation: PathBuf::from(TRASH).join(now_stamp().to_string()),
    };
    let copies = plan.operations.len() - plan.quarantine_count();
    // Mirror isolation is a separate phase. Never remove a file to make room
    // for a failed or incomplete transfer.
    let mut result = job.phase(workers, false, copies);
    if result.is_ok() && plan.quarantine_count() > 0 {
        result = planning::confirm_mirror(plan, ctrl)
            .map_err(|e| format!("源目录复查未通过，已跳过镜像隔离。{e}"))
            .and_then(|_| job.phase(workers, true, plan.quarantine_count()));
    }
    // Only empty directories are removed; durable partials survive cancellation.
    if forward {
        let _ = fs::remove_dir(plan.target.join(PARTS));
    }
    if backward {
        let _ = fs::remove_dir(plan.source.join(PARTS));
    }
    result
}

struct Run<'a> {
    plan: &'a Plan,
    ctrl: &'a Control,
    #[cfg(windows)]
    fast: [bool; 2],
    #[cfg(windows)]
    clone_blocks: bool,
    generation: PathBuf,
}

impl Run<'_> {
    fn phase(&self, workers: usize, deletes: bool, count: usize) -> Result<(), String> {
        let control = self.ctrl;
        let before = control.progress().3;
        control.parallel(
            self.plan.operations.len(),
            workers.min(count.max(1)),
            Vec::<u8>::new,
            |i, buffer| {
                let op = &self.plan.operations[i];
                if matches!(op, Operation::Delete(_)) != deletes {
                    return None;
                }
                // Grow on demand. A batch of 4 KiB files needs 4 KiB per
                // worker, not a full 1 MiB buffer per worker. Never shrink
                // during a pass or read with an empty verification buffer.
                let old_size = op.entry().previous.as_ref().map_or(0, |p| p.size);
                let needed = (op.size().max(old_size).clamp(4096, BUFFER as u64) as usize)
                    .next_power_of_two();
                if buffer.len() < needed {
                    buffer.resize(needed, 0);
                }
                control.begin_action(
                    &op.relative().to_string_lossy(),
                    op.size(),
                    self.plan.operation_label(i),
                );
                Some(
                    retry_operation(control, || match op {
                        Operation::Copy(e) => {
                            self.copy(&self.plan.source, &self.plan.target, i, e, buffer)
                        }
                        Operation::CopyBack(e) => {
                            self.copy(&self.plan.target, &self.plan.source, i, e, buffer)
                        }
                        Operation::Delete(e) => self.quarantine(e, buffer),
                    })
                    .map_err(crate::control::file_error),
                )
            },
        )?;
        let n = control.progress().3.saturating_sub(before);
        if n > 0 {
            let note = if !deletes && self.plan.quarantine_count() > 0 {
                "，已跳过镜像隔离"
            } else {
                ""
            };
            Err(format!("{n} 项失败{note}，请查看错误详情"))
        } else {
            Ok(())
        }
    }

    fn quarantine(&self, entry: &FileEntry, buffer: &mut [u8]) -> io::Result<()> {
        // A new source file, a detached drive or a new junction invalidates
        // this isolation operation even if the target has not changed.
        let mut path = self.plan.source.clone();
        check_dir(&path, false)?;
        for component in entry.relative.components() {
            path.push(component);
            match metadata(&path)? {
                None => break,
                Some(meta) if !meta.is_dir() => return Err(stale()),
                _ => (),
            }
        }
        if metadata(&self.plan.source.join(&entry.relative))?.is_some() {
            return Err(stale());
        }
        self.archive(&self.plan.target, &entry.relative, &entry.file, buffer)?;
        Ok(())
    }

    fn archive(
        &self,
        root: &Path,
        rel: &Path,
        state: &Snapshot,
        buffer: &mut [u8],
    ) -> io::Result<PathBuf> {
        let trash = checked_path(root, &self.generation.join(rel), true)?;
        let current = checked_path(root, rel, false)?;
        state.check(&metadata(&current)?.ok_or_else(stale)?)?;
        if let Some(expected) = state.digest.as_deref() {
            if &digest(&mut open_read(&current)?, buffer, self.ctrl)? != expected {
                return Err(stale());
            }
        }
        self.ctrl.check()?;
        publish(&current, &trash)?;
        if let Err(error) = metadata(&trash).and_then(|meta| state.check(&meta.ok_or_else(stale)?))
        {
            return Err(restore_on_error(&trash, &current, error));
        }
        Ok(trash)
    }

    fn copy(
        &self,
        source: &Path,
        target: &Path,
        _index: usize,
        entry: &FileEntry,
        buffer: &mut [u8],
    ) -> io::Result<()> {
        let src = checked_path(source, &entry.relative, false)?;
        let (mut input, meta) = open_source_meta(&src, self.ctrl)?;
        entry.file.check(&meta)?;
        #[cfg(windows)]
        if !self.ctrl.copy_acl()
            && entry.previous.is_none()
            && entry.file.size <= BUFFER as u64
            && !meta.permissions().readonly()
            && self.fast[usize::from(target == self.plan.source)]
        {
            return fast_path::copy_new(
                &mut input,
                target,
                entry,
                buffer,
                self.plan.verify,
                self.ctrl,
            );
        }
        #[cfg(windows)]
        if self.ctrl.copy_acl() {
            acl::prepare_parents(source, target, &entry.relative, self.ctrl)?;
        }
        let dest = checked_path(target, &entry.relative, !self.ctrl.copy_acl())?;
        match (&entry.previous, metadata(&dest)?) {
            (Some(old), Some(meta)) => old.check(&meta)?,
            (None, None) => (),
            _ => return Err(stale()),
        }
        let resumable = entry.file.size >= RESUME;
        let mut part = part_path(target, &entry.relative, resumable);
        // A cancelled ACL copy may leave a protected partial. Never publish
        // it in a later ordinary task that did not opt into copied rights.
        if resumable && self.ctrl.copy_acl() {
            part.set_extension("acl-part");
        }
        check_dir(&target.join(PARTS), false)?;
        let mut out = open_part(&part, resumable, self.ctrl.copy_acl())?;
        #[cfg(windows)]
        let mut clone_from = if self.clone_blocks && entry.file.size >= BUFFER as u64 {
            renames::open_original(self.plan, _index, &input)
        } else {
            None
        };
        let mut transferred = 0;
        let result = (|| -> io::Result<()> {
            #[cfg(windows)]
            if self.ctrl.copy_acl() {
                // Protect even an interrupted partial before writing data.
                acl::copy_file(&input, &out)?;
                self.ctrl.check()?;
            }
            let mut hasher =
                (self.plan.verify || entry.file.digest.is_some()).then(blake3::Hasher::new);
            if resumable {
                transferred = resume(
                    &mut input,
                    &mut out,
                    entry.file.size,
                    &mut hasher,
                    buffer,
                    self.ctrl,
                )?;
                self.ctrl.add(transferred);
            }
            let mut cloned = false;
            while transferred < entry.file.size {
                self.ctrl.check()?;
                let n = input.read(buffer)?;
                if n == 0 || transferred + n as u64 > entry.file.size {
                    return Err(stale());
                }
                self.ctrl.pace_local(n as u64)?;
                #[cfg(windows)]
                let reused = if let Some(old) = clone_from.as_ref() {
                    if n == BUFFER && transferred.is_multiple_of(BUFFER as u64) {
                        if renames::clone_block(old, &out, transferred) {
                            out.seek(SeekFrom::Start(transferred + n as u64))?;
                            true
                        } else {
                            // If the volume rejects cloning, overwrite any
                            // pre-extended range with the actual source bytes.
                            out.seek(SeekFrom::Start(transferred))?;
                            clone_from = None;
                            false
                        }
                    } else {
                        false
                    }
                } else {
                    false
                };
                #[cfg(not(windows))]
                let reused = false;
                if reused {
                    cloned = true;
                } else {
                    out.write_all(&buffer[..n])?;
                }
                if let Some(ref mut hasher) = hasher {
                    hasher.update(&buffer[..n]);
                }
                transferred += n as u64;
                self.ctrl.add(n as u64);
            }
            out.flush()?;
            if out.metadata()?.len() != entry.file.size {
                return Err(invalid("文件大小校验失败"));
            }
            if let Some(hasher) = hasher {
                let hash = hasher.finalize();
                if entry
                    .file
                    .digest
                    .as_deref()
                    .is_some_and(|expected| *expected != hash)
                {
                    return Err(stale());
                }
                if self.plan.verify || cloned {
                    out.rewind()?;
                    if digest(&mut out, buffer, self.ctrl)? != hash {
                        return Err(invalid("BLAKE3 内容校验失败"));
                    }
                }
            }
            out.set_times(fs::FileTimes::new().set_modified(entry.file.modified))?;
            if entry.file.size >= 64 * 1024 * 1024 {
                out.sync_all()?;
            }
            entry.file.check(&input.metadata()?)?;
            let src = checked_path(source, &entry.relative, false)?;
            entry.file.check(&metadata(&src)?.ok_or_else(stale)?)?;
            self.ctrl.check()?;
            let dest = checked_path(target, &entry.relative, false)?;
            check_dir(&target.join(PARTS), false)?;
            drop(out);
            let old = entry
                .previous
                .as_ref()
                .map(|state| self.archive(target, &entry.relative, state, buffer))
                .transpose()?;
            if let Err(error) = publish(&part, &dest) {
                return Err(match old {
                    Some(old) => restore_on_error(&old, &dest, error),
                    None => error,
                });
            }
            if meta.permissions().readonly() {
                fs::set_permissions(&dest, meta.permissions())?;
            }
            Ok(())
        })();
        if result.is_err() {
            self.ctrl.sub(transferred);
            if !resumable {
                let _ = fs::remove_file(&part);
            }
        }
        result
    }
}

fn restore_on_error(old: &Path, dest: &Path, error: io::Error) -> io::Error {
    match publish(old, dest) {
        Ok(()) => error,
        Err(e) => invalid(format!(
            "替换失败（{error}），旧文件留在隔离区，恢复失败（{e}）"
        )),
    }
}

pub(super) fn part_path(target: &Path, rel: &Path, resumable: bool) -> PathBuf {
    static ID: AtomicUsize = AtomicUsize::new(0);
    let name = if resumable {
        format!(
            "{}.part",
            blake3::hash(rel.as_os_str().as_encoded_bytes()).to_hex()
        )
    } else {
        format!(
            "{}-{}-{}.tmp",
            std::process::id(),
            now_stamp(),
            ID.fetch_add(1, Ordering::Relaxed)
        )
    };
    target.join(PARTS).join(name)
}

fn open_part(path: &Path, resumable: bool, _copy_acl: bool) -> io::Result<File> {
    let mut opts = OpenOptions::new();
    opts.read(true).write(true).create_new(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        if _copy_acl {
            use windows_sys::Win32::{
                Foundation::{GENERIC_READ, GENERIC_WRITE},
                Storage::FileSystem::WRITE_DAC,
            };
            opts.access_mode(GENERIC_READ | GENERIC_WRITE | WRITE_DAC);
        }
        opts.share_mode(0).custom_flags(0x00200000);
    }
    match opts.open(path) {
        Err(err) if resumable && err.kind() == io::ErrorKind::AlreadyExists => {
            if !metadata(path)?.is_some_and(|meta| meta.is_file()) {
                return Err(stale());
            }
            let file = opts.create_new(false).open(path)?;
            if is_link(&file.metadata()?) {
                return Err(stale());
            }
            check_single_link(&file)?;
            Ok(file)
        }
        result => result,
    }
}

// Neither the name nor the timestamp of a partial is trustworthy. Compare
// all existing bytes against the current source, truncating at the first
// mismatching block. This also handles changed sources of the same size.
pub(super) fn resume(
    input: &mut File,
    out: &mut File,
    size: u64,
    hasher: &mut Option<blake3::Hasher>,
    buffer: &mut [u8],
    ctrl: &Control,
) -> io::Result<u64> {
    let len = out.metadata()?.len();
    if len == 0 {
        return Ok(0);
    }
    let (a, b) = buffer.split_at_mut(buffer.len() / 2);
    let mut valid = 0u64;
    while valid < len.min(size) {
        ctrl.check()?;
        let n = (len.min(size) - valid).min(a.len() as u64) as usize;
        input.read_exact(&mut a[..n])?;
        out.read_exact(&mut b[..n])?;
        if a[..n] != b[..n] {
            break;
        }
        if let Some(ref mut hasher) = hasher {
            hasher.update(&a[..n]);
        }
        valid += n as u64;
    }
    if valid != len {
        out.set_len(valid)?;
        out.seek(SeekFrom::Start(valid))?;
        input.seek(SeekFrom::Start(valid))?;
    }
    Ok(valid)
}

pub(super) fn retry_operation<T>(
    ctrl: &Control,
    mut operation: impl FnMut() -> io::Result<T>,
) -> io::Result<T> {
    const DELAYS: [u64; 8] = [150, 450, 1200, 2400, 4000, 4000, 4000, 4000];
    let limit = ctrl.retries().min(DELAYS.len());
    let mut retries = 0;
    loop {
        ctrl.check()?;
        match operation() {
            Err(error) if crate::control::locked(&error) && ctrl.delay_budget() > 0 => {
                return Err(error)
            }
            Err(error) if retries < limit && is_retryable(&error) => {
                if !crate::control::locked(&error) {
                    ctrl.throttle();
                }
                for _ in 0..DELAYS[retries] / 50 {
                    ctrl.check()?;
                    thread::sleep(Duration::from_millis(50));
                }
                retries += 1;
            }
            result => return result,
        }
    }
}

fn is_retryable(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::TimedOut
            | io::ErrorKind::WouldBlock
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::BrokenPipe
            | io::ErrorKind::UnexpectedEof
            | io::ErrorKind::NetworkDown
            | io::ErrorKind::NetworkUnreachable
    ) || (cfg!(windows)
        && matches!(
            error.raw_os_error(),
            Some(32 | 33 | 53 | 54 | 59 | 64 | 121 | 1231)
        ))
}
