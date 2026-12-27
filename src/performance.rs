//! Queue policy is separate from the approved transfer plan. Each item takes
//! its own snapshot, shared by its file workers and native upload streams.
use crate::store::Job;
use serde::{Deserialize, Serialize};
use std::{
    io::{self, Read},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Condvar, Mutex, OnceLock,
    },
    time::{Duration, Instant},
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Preset {
    #[default]
    Smart,
    Fast,
    Low,
    Game,
}

impl Preset {
    pub const ALL: [Self; 4] = [Self::Smart, Self::Fast, Self::Low, Self::Game];
    pub fn label(self) -> &'static str {
        match self {
            Self::Smart => "智能",
            Self::Fast => "极速",
            Self::Low => "低占用",
            Self::Game => "游戏",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Policy {
    pub preset: Preset,
    pub max_workers: u32,
    pub upload_mib: u32,
    pub download_mib: u32,
    pub local_mib: u32,
}

impl Policy {
    pub fn normalize(&mut self) {
        self.max_workers = self.max_workers.min(32);
        self.upload_mib = self.upload_mib.min(10240);
        self.download_mib = self.download_mib.min(10240);
        self.local_mib = self.local_mib.min(10240);
    }

    pub fn parallel_jobs(self) -> usize {
        match self.preset {
            Preset::Smart | Preset::Fast => 3,
            Preset::Low => 2,
            Preset::Game => 1,
        }
    }

    pub fn workers(self, job: &Job) -> usize {
        let preset = match self.preset {
            Preset::Smart | Preset::Fast => 32,
            Preset::Low => 2,
            Preset::Game => 1,
        };
        let max = if self.max_workers == 0 {
            32
        } else {
            self.max_workers as usize
        };
        job.ceiling().min(preset).min(max).max(1)
    }

    pub(crate) fn initial(self, job: &Job) -> usize {
        let cap = self.workers(job);
        if self.preset == Preset::Fast {
            cap
        } else {
            cap.min(job.workers())
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) enum Direction {
    Upload,
    Download,
    Local,
}

// Elapsed time excludes pauses, so a long pause cannot release several
// workers' outstanding reservations as a burst on resume.
struct Clock {
    start: Instant,
    paused: Option<Instant>,
    deadlines: [Duration; 3],
}
impl Default for Clock {
    fn default() -> Self {
        Self {
            start: Instant::now(),
            paused: None,
            deadlines: [Duration::ZERO; 3],
        }
    }
}
impl Clock {
    fn reserve(&mut self, dir: Direction, bytes: u64, rate: u32) -> Duration {
        let now = self.start.elapsed();
        let next = &mut self.deadlines[dir as usize];
        let nanos = (bytes as u128 * 1_000_000_000).div_ceil((rate as u128) << 20);
        // Credit a small amount of scheduler jitter/network time; never bank
        // whole seconds of idle time or issue a large burst on a slow link.
        let floor = now.saturating_sub(Duration::from_millis(4));
        *next = (*next)
            .max(floor)
            .saturating_add(Duration::from_nanos(nanos.min(u64::MAX as u128) as u64));
        *next
    }
}

#[derive(Default)]
pub(crate) struct Flow {
    pub cancel: Arc<AtomicBool>,
    pub paused: AtomicBool,
    config: OnceLock<(Policy, usize)>,
    clock: Mutex<Clock>,
    wake: Condvar,
}
impl Flow {
    pub fn configure(&self, mut policy: Policy, job: &Job) {
        policy.normalize();
        self.config.get_or_init(|| (policy, policy.workers(job)));
    }
    pub fn policy(&self) -> Policy {
        self.config.get().map_or_else(Policy::default, |v| v.0)
    }
    pub fn cap(&self, requested: usize) -> usize {
        self.config
            .get()
            .map_or(requested, |v| requested.min(v.1))
            .max(1)
    }
    pub fn cancel(&self) {
        let _guard = self.clock.lock().unwrap_or_else(|e| e.into_inner());
        self.cancel.store(true, Ordering::Release);
        self.wake.notify_all();
    }
    pub fn pause(&self, pause: bool) {
        let mut clock = self.clock.lock().unwrap_or_else(|e| e.into_inner());
        if pause {
            clock.paused.get_or_insert_with(Instant::now);
        } else if let Some(at) = clock.paused.take() {
            clock.start += at.elapsed();
        }
        self.paused.store(pause, Ordering::Release);
        self.wake.notify_all();
    }
    pub fn check(&self) -> io::Result<()> {
        if self.paused.load(Ordering::Acquire) {
            return self.pace(Direction::Local, 0);
        }
        self.check_cancel()
    }
    fn check_cancel(&self) -> io::Result<()> {
        if self.cancel.load(Ordering::Acquire) {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "已取消"));
        }
        Ok(())
    }
    pub fn pace(&self, dir: Direction, bytes: u64) -> io::Result<()> {
        let policy = self.policy();
        let rate = match dir {
            Direction::Upload => policy.upload_mib,
            Direction::Download => policy.download_mib,
            Direction::Local => policy.local_mib,
        };
        let limited = bytes != 0 && rate != 0;
        if !limited && !self.paused.load(Ordering::Acquire) {
            return self.check_cancel();
        }
        let mut clock = self.clock.lock().unwrap_or_else(|e| e.into_inner());
        let mut deadline = None;
        loop {
            self.check_cancel()?;
            if clock.paused.is_some() {
                clock = self.wake.wait(clock).unwrap_or_else(|e| e.into_inner());
                continue;
            }
            if !limited {
                return Ok(());
            }
            let target = *deadline.get_or_insert_with(|| clock.reserve(dir, bytes, rate));
            let wait = target.saturating_sub(clock.start.elapsed());
            // Coalesce tiny I/O calls. The allowance is shared, never per worker.
            if wait <= Duration::from_millis(4) {
                return Ok(());
            }
            (clock, _) = self
                .wake
                .wait_timeout(clock, wait)
                .unwrap_or_else(|e| e.into_inner());
        }
    }
}

pub(crate) struct Upload<R> {
    pub flow: Arc<Flow>,
    pub input: R,
}
impl<R: Read> Read for Upload<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        // Interrupted would cause std::io::copy to retry a cancelled request.
        let abort = |_| io::Error::new(io::ErrorKind::ConnectionAborted, "已取消上传");
        self.flow.check().map_err(abort)?;
        let n = self.input.read(buf)?;
        self.flow.pace(Direction::Upload, n as u64).map_err(abort)?;
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        store::{End, Kind},
        Control,
    };
    use std::{sync::mpsc, thread};

    #[test]
    fn presets_preserve_job_signature_and_worker_ceiling() {
        let job = Job {
            target: End {
                kind: Kind::Baidu,
                ..Default::default()
            },
            ..Default::default()
        };
        let before = job.signature();
        let mut policy: Policy = serde_json::from_str("{}").unwrap();
        assert_eq!(policy, Policy::default());
        for (preset, initial, cap, tasks) in [
            (Preset::Smart, 4, 8, 3),
            (Preset::Fast, 8, 8, 3),
            (Preset::Low, 2, 2, 2),
            (Preset::Game, 1, 1, 1),
        ] {
            policy.preset = preset;
            let c = Control::default();
            c.configure(&policy, &job);
            c.start_transfer(&job);
            assert_eq!(c.limit(32), initial);
            assert_eq!(c.worker_cap(32), cap);
            assert_eq!(policy.parallel_jobs(), tasks);
            assert_eq!(job.signature(), before);
        }
        policy.preset = Preset::Fast;
        policy.max_workers = 3;
        assert_eq!(policy.workers(&job), 3);
        let manual = Job { workers: 1, ..job };
        assert_eq!(policy.workers(&manual), 1);
        policy.max_workers = 100;
        policy.local_mib = u32::MAX;
        policy.normalize();
        assert_eq!((policy.max_workers, policy.local_mib), (32, 10240));
    }

    #[test]
    fn parallel_workers_share_one_budget_per_direction() {
        let c = Control::default();
        c.configure(
            &Policy {
                local_mib: 1,
                ..Default::default()
            },
            &Job::default(),
        );
        let start = Instant::now();
        thread::scope(|s| {
            for _ in 0..4 {
                s.spawn(|| c.pace_local(64 * 1024).unwrap());
            }
        });
        assert!(start.elapsed() >= Duration::from_millis(220));
        let mut clock = Clock::default();
        let up = clock.reserve(Direction::Upload, 1024 * 1024, 1);
        let down = clock.reserve(Direction::Download, 1024 * 1024, 2);
        assert!(down < up);
        assert_eq!(
            clock.reserve(Direction::Upload, 1024 * 1024, 1),
            up + Duration::from_secs(1)
        );
    }

    #[test]
    fn paused_stream_and_long_reservations_wake_on_cancel() {
        let c = Control::default();
        c.configure(
            &Policy {
                upload_mib: 1,
                download_mib: 1,
                ..Default::default()
            },
            &Job::default(),
        );
        let (tx, rx) = mpsc::channel();
        thread::scope(|s| {
            s.spawn(|| tx.send(c.pace_download(20 << 20)).unwrap());
            assert!(rx.recv_timeout(Duration::from_millis(40)).is_err());
            c.pause(true);
            c.cancel();
            assert!(rx.recv_timeout(Duration::from_secs(2)).unwrap().is_err());
        });
        let err = c
            .upload_reader(io::Cursor::new([1u8]))
            .read(&mut [0])
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::ConnectionAborted);
        let other = Control::default();
        other.pace_local(1 << 20).unwrap();
        assert_eq!(other.policy(), Policy::default());
    }

    #[test]
    fn upload_stream_counts_only_bytes_read_and_waits_for_resume() {
        let c = Control::default();
        c.configure(
            &Policy {
                upload_mib: 1,
                ..Default::default()
            },
            &Job::default(),
        );
        let mut reader = c.upload_reader(io::Cursor::new(vec![7u8; 128 * 1024]));
        c.pause(true);
        let (tx, rx) = mpsc::channel();
        thread::scope(|s| {
            s.spawn(|| {
                let mut data = Vec::new();
                let n = reader.read_to_end(&mut data).unwrap();
                tx.send(n).unwrap();
            });
            let paused = rx.recv_timeout(Duration::from_millis(50));
            let resume = Instant::now();
            c.pause(false);
            assert!(paused.is_err());
            assert_eq!(rx.recv_timeout(Duration::from_secs(4)).unwrap(), 128 * 1024);
            assert!(resume.elapsed() >= Duration::from_millis(100));
        });
    }
}
