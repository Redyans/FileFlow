use std::{
    sync::{
        atomic::{AtomicUsize, Ordering::Relaxed},
        Mutex,
    },
    time::{Duration, Instant},
};

#[derive(Clone)]
pub(crate) struct FileProgress {
    pub name: String,
    pub action: String,
    pub status: String,
    pub error: Option<String>,
    pub transferred: u64,
    pub size: u64,
    pub speed: f64,
}
pub(crate) struct Active {
    row: FileProgress,
    last: Instant,
    sample: u64,
}
impl Active {
    pub fn new(name: &str, size: u64, action: &str) -> Self {
        Self {
            row: FileProgress {
                name: name.into(),
                action: action.into(),
                status: "传输中".into(),
                error: None,
                transferred: 0,
                size,
                speed: 0.0,
            },
            last: Instant::now(),
            sample: 0,
        }
    }
    pub fn add(&mut self, n: u64) {
        self.row.transferred = self.row.transferred.saturating_add(n)
    }
    pub fn sub(&mut self, n: u64) {
        self.row.transferred = self.row.transferred.saturating_sub(n);
        self.sample = self.sample.min(self.row.transferred)
    }
    pub fn name(&self) -> &str {
        &self.row.name
    }
    pub fn read(&mut self) -> FileProgress {
        let dt = self.last.elapsed().as_secs_f64();
        if dt >= 0.65 {
            self.row.speed = self.row.transferred.saturating_sub(self.sample) as f64 / dt;
            self.last = Instant::now();
            self.sample = self.row.transferred;
        }
        self.row.clone()
    }
}

#[derive(Default)]
pub(crate) struct Adaptive {
    cap: AtomicUsize,
    current: AtomicUsize,
    state: Mutex<Option<Window>>,
}
struct Window {
    pressure: Option<crate::platform::Pressure>,
    last: Instant,
    bytes: u64,
    files: u64,
    rate: f64,
    slow: u8,
    hold: u8,
}
impl Window {
    fn new() -> Self {
        Self {
            pressure: None,
            last: Instant::now(),
            bytes: 0,
            files: 0,
            rate: 0.,
            slow: 0,
            hold: 0,
        }
    }
}
impl Adaptive {
    pub fn monitor_pressure(&self) {
        if let Some(window) = self.state.lock().unwrap().as_mut() {
            let mut probe = crate::platform::Pressure::default();
            if probe.sample() {
                self.current.store(self.limit(2), Relaxed);
            }
            window.pressure = Some(probe);
        }
    }
    pub fn setup(&self, cap: usize, initial: usize, dynamic: bool) {
        let cap = cap.clamp(1, 32);
        self.cap.store(cap, Relaxed);
        self.current.store(initial.clamp(1, cap), Relaxed);
        *self.state.lock().unwrap() = dynamic.then(Window::new);
    }
    pub fn limit(&self, n: usize) -> usize {
        match self.current.load(Relaxed) {
            0 => n.max(1),
            k => n.min(k).max(1),
        }
    }
    pub fn backoff(&self) {
        if let Some(w) = self.state.lock().unwrap().as_mut() {
            if w.hold < 3 {
                self.current.store(self.limit(32).div_ceil(2), Relaxed);
            }
            w.slow = 0;
            w.hold = 3;
            w.rate = 0.;
        }
    }
    // Bytes plus a small file cost tracks throughput for metadata-heavy directory trees.
    pub fn sample(&self, files: u64, bytes: u64, now: Instant) {
        let mut guard = self.state.lock().unwrap();
        let Some(w) = guard.as_mut() else { return };
        let elapsed = now.saturating_duration_since(w.last);
        if elapsed < Duration::from_millis(1400) {
            return;
        }
        let load =
            bytes.saturating_sub(w.bytes) as f64 + files.saturating_sub(w.files) as f64 * 65536.;
        w.last = now;
        w.bytes = bytes;
        w.files = files;
        if load == 0. || elapsed > Duration::from_secs(12) {
            w.rate = 0.;
            return;
        }
        let rate = load / elapsed.as_secs_f64();
        let mut n = self.limit(32);
        if w.pressure.as_mut().is_some_and(|p| p.sample()) {
            self.current
                .store(n.saturating_sub(n.div_ceil(4)).max(1), Relaxed);
            w.hold = 2;
            w.slow = 0;
            w.rate = 0.;
            return;
        }
        if w.hold > 0 {
            w.hold -= 1;
            w.slow = 0;
        } else if w.rate > 0. && rate < w.rate * 0.78 {
            w.slow += 1;
            if w.slow >= 2 {
                n = n.saturating_sub(n.div_ceil(4)).max(1);
                w.slow = 0;
                w.hold = 2;
                w.rate = rate;
            }
        } else {
            w.slow = 0;
            if w.rate == 0. || rate >= w.rate * 0.96 {
                n = (n + 1).min(self.cap.load(Relaxed));
            }
        }
        w.rate = if w.rate == 0. {
            rate
        } else {
            0.75 * w.rate + 0.25 * rate
        };
        self.current.store(n, Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn ramp_decline_and_throttle() {
        let a = Adaptive::default();
        a.setup(8, 4, true);
        let t = Instant::now();
        let mut bytes = 0;
        for (i, n) in [10_000, 10_000, 1000, 1000].into_iter().enumerate() {
            bytes += n;
            a.sample(0, bytes, t + Duration::from_secs((i + 1) as u64 * 2));
            if i == 1 {
                assert_eq!(a.limit(8), 6)
            }
        }
        assert_eq!(a.limit(8), 4);
        a.backoff();
        a.backoff();
        assert_eq!(a.limit(8), 2);
        a.setup(8, 8, false);
        a.backoff();
        assert_eq!(a.limit(8), 8);
    }
}
