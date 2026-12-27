//! The desktop and service share one bounded queue. A confirmed manual plan
//! stays tied to its original inputs (including the snapshot), never a row index.
use crate::{
    core::{paths, JobMode},
    engine::{self, Plan, Work},
    store::*,
    Control,
};
use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};
pub(crate) const PARALLEL: usize = 3;
pub(crate) struct Entry {
    pub job: Job,
    pub manual: bool,
    retry: bool,
    plan: Option<Plan>,
    batch: Option<crate::schedule::Batch>,
    pub work: Option<Work<(String, Option<Job>)>>,
}
impl Entry {
    pub fn ctrl(&self) -> Option<&Control> {
        self.work.as_ref().map(|w| w.ctrl.as_ref())
    }
    pub fn state(&self) -> &'static str {
        match self.ctrl() {
            None => "等待中",
            Some(c) if c.cancelled() => "停止中",
            Some(c) if c.paused() => "已暂停",
            Some(c) if c.wait_message().starts_with("正在等待源文件") => "等待写入",
            Some(c) if c.wait_message().starts_with("正在等待网盘") => "等待网盘",
            Some(c) if !c.wait_message().is_empty() => "等待目录",
            Some(c) if c.pending() > 0 => "待补传",
            _ => "执行中",
        }
    }
}
pub(crate) struct Finished {
    pub original: Job,
    pub result: Res<String>,
    pub issues: Vec<String>,
    pub approved: Option<Job>,
    pub activity: Vec<crate::transfer_stats::FileProgress>,
    pub failed_paths: Vec<String>,
    pub failed_paths_complete: bool,
    pub cancelled: bool,
    pub retry: bool,
}
#[derive(Default)]
pub(crate) struct Queue {
    pub entries: Vec<Entry>,
    pub options: RuntimeOptions,
    hold: bool,
    locks: Arc<Mutex<Vec<Arc<Claims>>>>,
}
impl Queue {
    pub fn empty(&self) -> bool {
        self.entries.is_empty()
    }
    pub fn cloud_busy(&self) -> bool {
        self.entries.iter().any(|e| {
            e.job.has(Kind::Remote) || e.job.source.kind.native() || e.job.target.kind.native()
        })
    }
    pub fn find(&self, j: &Job) -> Option<&Entry> {
        self.entries.iter().find(|e| &e.job == j)
    }
    pub fn push(&mut self, j: Job, plan: Option<Plan>) -> Res<()> {
        self.push_with_batch(j, plan, None)
    }
    pub fn push_with_batch(
        &mut self,
        j: Job,
        plan: Option<Plan>,
        batch: Option<crate::schedule::Batch>,
    ) -> Res<()> {
        if self.entries.len() >= 128 {
            return Err("队列已满，请等待部分任务完成".into());
        }
        if self
            .entries
            .iter()
            .any(|e| e.job == j && (plan.is_some() || e.work.is_none()))
        {
            return Err("此任务已在队列中".into());
        }
        let retry = plan.as_ref().is_some_and(Plan::is_retry);
        self.entries.push(Entry {
            job: j,
            manual: plan.is_some(),
            retry,
            plan,
            batch,
            work: None,
        });
        Ok(())
    }
    pub fn pause_all(&mut self, value: bool) {
        self.hold = value;
        for e in &self.entries {
            if let Some(c) = e.ctrl() {
                c.pause(value)
            }
        }
    }
    pub fn held(&self) -> bool {
        self.hold
    }
    pub fn stop(&mut self, i: usize) {
        if let Some(c) = self.entries[i].ctrl() {
            c.cancel()
        } else {
            self.entries.remove(i);
        }
    }
    pub fn cancel_all(&mut self) {
        self.entries.retain(|e| {
            if let Some(c) = e.ctrl() {
                c.cancel();
                true
            } else {
                false
            }
        });
    }
    pub fn tick(&mut self, dir: &Path, jobs: &[Job]) -> Vec<Finished> {
        let mut completed = vec![];
        self.entries.retain_mut(|e| {
            if let Some(w) = e.work.as_mut() {
                if let Some(result) = w.poll() {
                    let cancelled = w.ctrl.cancelled();
                    let (message, approved) = match result {
                        Ok((msg, armed)) => (Ok(msg), armed),
                        Err(err) => (
                            Err(if cancelled {
                                "已停止，可重新预览后继续".into()
                            } else {
                                err
                            }),
                            None,
                        ),
                    };
                    completed.push(Finished {
                        original: e.job.clone(),
                        result: message,
                        approved,
                        issues: w.ctrl.errors(),
                        activity: w.ctrl.activity_snapshot(),
                        // A cancellation is not a new failure manifest. Keep
                        // the previous retry candidates intact in the UI.
                        failed_paths: if cancelled {
                            let _ = w.ctrl.take_failed_paths();
                            vec![]
                        } else {
                            w.ctrl.take_failed_paths().unwrap_or_default()
                        },
                        failed_paths_complete: !cancelled && w.ctrl.failed_paths_complete(),
                        cancelled,
                        retry: e.retry,
                    });
                    return false;
                }
            } else if !jobs.contains(&e.job) {
                completed.push(Finished {
                    original: e.job.clone(),
                    result: Err("排队期间任务已修改或移除，已取消旧任务".into()),
                    approved: None,
                    issues: vec![],
                    activity: vec![],
                    failed_paths: vec![],
                    failed_paths_complete: true,
                    cancelled: true,
                    retry: false,
                });
                return false;
            }
            true
        });
        if self.hold {
            return completed;
        }
        let mut running = self.entries.iter().filter(|e| e.work.is_some()).count();
        for i in 0..self.entries.len() {
            if running >= self.options.policy.parallel_jobs().min(PARALLEL) {
                break;
            }
            let e = &self.entries[i];
            if e.work.is_some()
                || self
                    .entries
                    .iter()
                    .any(|other| other.work.is_some() && other.job == e.job)
            {
                continue;
            }
            let e = &mut self.entries[i];
            let mut j = e.job.clone();
            let plan = e.plan.take();
            let retry = e.retry;
            let batch = e.batch.take();
            let locks = self.locks.clone();
            let d = dir.to_owned();
            let options = self.options;
            e.work = Some(Work::spawn("执行完成", move |c| {
                c.configure(&options.policy, &j);
                c.tune_worker();
                let start = std::time::Instant::now();
                let arm = plan.is_some() && !retry && j.trigger != Trigger::Manual;
                let prepare = (|| -> Res<Guard> {
                    let locked = Guard::acquire(locks, &d, &j, c)?;
                    if arm {
                        crate::schedule::bind(&mut j)?
                    } else if retry && j.armed() {
                        crate::schedule::check_device(&j)?
                    }
                    Ok(locked)
                })();
                let _guard = match prepare {
                    Ok(guard) => guard,
                    Err(e) => {
                        let _ = Record::new(
                            &j,
                            c,
                            0,
                            start,
                            if c.cancelled() {
                                "已取消"
                            } else {
                                "准备失败"
                            },
                            false,
                        )
                        .log(&d);
                        return Err(e);
                    }
                };
                let msg =
                    engine::run_queued(&d, &j, plan, c, batch.as_ref(), options.isolation_limit)?;
                if let Some(batch) = batch {
                    batch.complete();
                }
                if arm {
                    j.approved = j.signature();
                }
                Ok((msg, arm.then_some(j)))
            }));
            running += 1;
        }
        completed
    }
}
impl Drop for Queue {
    fn drop(&mut self) {
        self.cancel_all()
    }
}
#[derive(Debug)]
struct Claim {
    scope: String,
    root: PathBuf,
    write: bool,
}
type Claims = Vec<Claim>;
fn overlap(a: &Claims, b: &Claims) -> bool {
    a.iter().any(|x| {
        b.iter().any(|y| {
            x.scope == y.scope
                && (x.write || y.write)
                && (x.root.starts_with(&y.root) || y.root.starts_with(&x.root))
        })
    })
}
fn claims(dir: &Path, j: &Job, c: &Control) -> Res<Claims> {
    engine::validate(dir, j)?;
    let mut result = vec![];
    let bridge = if j.has(Kind::Remote) {
        Some(Vault::bridge(dir)?)
    } else {
        None
    };
    for (i, e) in [&j.source, &j.target].into_iter().enumerate() {
        let (scope, root) = match e.kind {
            Kind::Local => ("disk".to_owned(), e.path.clone()),
            Kind::Remote => {
                let p = bridge.as_ref().unwrap().backing(&e.path, c)?;
                if Path::new(&p).is_absolute() {
                    ("disk".to_owned(), p)
                } else {
                    let (name, p) = p.split_once(':').ok_or("无效的云盘路径")?;
                    (
                        format!("cloud-{}", name.to_uppercase()),
                        format!("/{}", p.trim_matches('/')),
                    )
                }
            }
            _ => {
                if !e.kind.native() {
                    return Err("未知的连接类型".into());
                }
                (format!("native-{:?}", e.kind), e.path.clone())
            }
        };
        let root = if scope == "disk" {
            paths::key(&paths::root(Path::new(&root)).map_err(err)?).map_err(err)?
        } else {
            root.to_uppercase()
        };
        result.push(Claim {
            scope,
            root: root.into(),
            write: i == 1 || j.mode == JobMode::TwoWay,
        });
    }
    Ok(result)
}
struct Guard {
    active: Arc<Mutex<Vec<Arc<Claims>>>>,
    own: Arc<Claims>,
}
impl Guard {
    fn acquire(
        active: Arc<Mutex<Vec<Arc<Claims>>>>,
        dir: &Path,
        j: &Job,
        c: &Control,
    ) -> Res<Self> {
        let own = Arc::new(claims(dir, j, c)?);
        loop {
            c.check().map_err(err)?;
            {
                let mut list = active.lock().map_err(err)?;
                if !list.iter().any(|a| overlap(a, &own)) {
                    list.push(own.clone());
                    break;
                }
            }
            c.set_wait("目录与其他任务重叠，等待该任务释放");
            std::thread::sleep(Duration::from_millis(150));
        }
        c.set_wait("");
        Ok(Self { active, own })
    }
}
impl Drop for Guard {
    fn drop(&mut self) {
        self.active
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|p| !Arc::ptr_eq(p, &self.own))
    }
}
