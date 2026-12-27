//! 多个有界 Range 共用同一个临时文件。校验表与串行下载兼容，每 1 MiB 一条，
//! 允许中间出现未完成的空洞。只在完成整个块且提交校验值之后才增加文件进度。
use super::*;
use std::{collections::VecDeque, ops::Range, sync::atomic::AtomicBool};

const MISMATCH: &str = "下载文件写入校验失败，请检查本地磁盘并重试";
const INTERRUPTED: &str = "网盘分段下载中断，重新运行任务可续传已校验的部分";

pub(super) struct Download<'a> {
    pub(super) client: &'a Client,
    pub(super) link: &'a Url,
    pub(super) size: u64,
    pub(super) lanes: usize,
}

struct Destination<'a, 'c> {
    file: &'a mut File,
    sums: &'a mut File,
    progress: &'a mut Progress<'c>,
}

impl Destination<'_, '_> {
    fn write(&mut self, offset: u64, bytes: &[u8], hash: blake3::Hash) -> Result<()> {
        self.file.seek(SeekFrom::Start(offset)).map_err(|_| LOCAL)?;
        self.file.write_all(bytes).map_err(|_| LOCAL)?;
        self.sums
            .seek(SeekFrom::Start((offset / CHECKPOINT) * 32))
            .map_err(|_| LOCAL)?;
        self.sums.write_all(hash.as_bytes()).map_err(|_| LOCAL)?;
        self.progress.add(bytes.len() as u64);
        Ok(())
    }

    /// 启动时只跳过校验通过的块。传输后必须逐块回读全部数据，且不能再有空洞。
    fn inspect(&mut self, size: u64, final_pass: bool) -> Result<VecDeque<Range<u64>>> {
        let available = self.file.metadata().map_err(|_| LOCAL)?.len();
        if final_pass && available != size {
            return Err(MISMATCH.into());
        }
        if available > size {
            self.file.set_len(size).map_err(|_| LOCAL)?;
        }
        self.file.rewind().map_err(|_| LOCAL)?;
        self.sums.rewind().map_err(|_| LOCAL)?;
        let checks = self.sums.metadata().map_err(|_| LOCAL)?.len() / 32;
        let mut gaps: VecDeque<Range<u64>> = VecDeque::new();
        let mut offset = 0;
        let mut buf = vec![0; CHECKPOINT as usize];
        let mut expected = [0; 32];
        while offset < size && offset / CHECKPOINT < checks {
            check(self.progress.ctrl)?;
            let len = (size - offset).min(CHECKPOINT);
            if offset + len > available || gaps.len() >= 4096 {
                // 异常碎片化的断点只保留前面的记录，限制内存使用。
                break;
            }
            self.sums.read_exact(&mut expected).map_err(|_| LOCAL)?;
            self.file
                .read_exact(&mut buf[..len as usize])
                .map_err(|_| LOCAL)?;
            if blake3::hash(&buf[..len as usize]).as_bytes() == &expected {
                if !final_pass {
                    self.progress.add(len);
                }
            } else if final_pass {
                return Err(MISMATCH.into());
            } else if let Some(gap) = gaps.back_mut().filter(|gap| gap.end == offset) {
                gap.end += len;
            } else {
                gaps.push_back(offset..offset + len);
            }
            offset += len;
        }
        if offset != size {
            if final_pass {
                return Err(MISMATCH.into());
            }
            self.sums
                .set_len((offset / CHECKPOINT) * 32)
                .map_err(|_| LOCAL)?;
            gaps.push_back(offset..size);
        }
        Ok(gaps)
    }
}

impl Download<'_> {
    /// Ok(false) 表示服务器忽略或拒绝有界范围，释放所有并发请求后才允许串行重取。
    pub(super) fn run(
        &self,
        file: &mut File,
        sums: &mut File,
        progress: &mut Progress<'_>,
    ) -> Result<bool> {
        let ctrl = progress.ctrl;
        let mut sink = Destination {
            file,
            sums,
            progress,
        };
        let pending = sink.inspect(self.size, false)?;
        // 小于 256 MiB 时优先均分，较大的文件限制单条请求跨度，避免大量小请求。
        let step = self
            .size
            .div_ceil(CHECKPOINT)
            .div_ceil(self.lanes as u64)
            .min(64)
            * CHECKPOINT;
        let count = pending
            .iter()
            .map(|p| (p.end - p.start).div_ceil(step))
            .sum::<u64>()
            .min(self.lanes as u64) as usize;
        let pending = Mutex::new(pending);
        let sink = Mutex::new(sink);
        let stop = AtomicBool::new(false);
        let error = Mutex::new(None);
        let worker = || -> Result<()> {
            while !stop.load(Ordering::Acquire) {
                check(ctrl)?;
                let mut span = {
                    let mut pending = pending.lock().map_err(|_| LOCAL)?;
                    let Some(first) = pending.front_mut() else {
                        break;
                    };
                    let end = first.start.saturating_add(step).min(first.end);
                    let span = first.start..end;
                    first.start = end;
                    if first.is_empty() {
                        pending.pop_front();
                    }
                    span
                };
                let mut attempts = 0;
                while !span.is_empty() && !stop.load(Ordering::Acquire) {
                    let _permit = self.client.permit(ctrl)?;
                    if stop.load(Ordering::Acquire) {
                        break;
                    }
                    let Some(mut response) = self.client.open_download(
                        self.link,
                        span.clone(),
                        self.size,
                        true,
                        ctrl,
                    )?
                    else {
                        stop.store(true, Ordering::Release);
                        return Ok(());
                    };
                    // 仅实际占用请求额度的下载分配接收缓存，排队中的分段不占内存。
                    let mut buffer = vec![0; CHECKPOINT as usize];
                    while !span.is_empty() {
                        let n = (span.end - span.start).min(CHECKPOINT) as usize;
                        let mut received = 0;
                        while received < n {
                            check(ctrl)?;
                            if stop.load(Ordering::Acquire) {
                                return Ok(());
                            }
                            match response.read(&mut buffer[received..n]) {
                                Ok(0) | Err(_) => break,
                                Ok(n) => {
                                    ctrl.pace_download(n as u64)?;
                                    received += n;
                                }
                            }
                        }
                        if received < n {
                            if attempts >= ctrl.retries() {
                                return Err(INTERRUPTED.into());
                            }
                            attempts += 1;
                            // 只重取这个范围内尚未提交的部分，重新申请额度。
                            break;
                        }
                        if span.start + n as u64 == span.end
                            && response.read(&mut [0]).map_err(|_| CHANGED)? != 0
                        {
                            return Err(CHANGED.into());
                        }
                        check(ctrl)?;
                        let bytes = &buffer[..n];
                        let hash = blake3::hash(bytes);
                        sink.lock()
                            .map_err(|_| LOCAL)?
                            .write(span.start, bytes, hash)?;
                        span.start += n as u64;
                    }
                }
            }
            Ok(())
        };
        let execute = || {
            if let Err(e) = worker() {
                stop.store(true, Ordering::Release);
                error
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .get_or_insert(e);
            }
        };
        if count > 0 {
            std::thread::scope(|scope| {
                for _ in 1..count {
                    if std::thread::Builder::new()
                        .name("FileFlow-Baidu-range".into())
                        .spawn_scoped(scope, || {
                            ctrl.tune_worker();
                            execute()
                        })
                        .is_err()
                    {
                        break;
                    }
                }
                execute();
            });
        }
        check(ctrl)?;
        let mut sink = sink.into_inner().map_err(|_| LOCAL)?;
        if let Some(e) = error.into_inner().map_err(|_| LOCAL)? {
            if e == CHANGED {
                reset_tail(sink.sums, 0)?;
            }
            return Err(e);
        }
        if stop.load(Ordering::Acquire) {
            reset_tail(sink.file, 0)?;
            reset_tail(sink.sums, 0)?;
            sink.progress.reset();
            return Ok(false);
        }
        sink.file.flush().map_err(|_| LOCAL)?;
        sink.sums.flush().map_err(|_| LOCAL)?;
        if sink.progress.bytes != self.size {
            return Err(MISMATCH.into());
        }
        sink.inspect(self.size, true)?;
        Ok(true)
    }
}
