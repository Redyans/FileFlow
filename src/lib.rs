mod baidu;
mod caption;
mod control;
mod mtime;
mod native;
mod queue;
mod snapshot;
mod transfer_stats;
mod ui;
mod virtual_drive;
pub use control::Control;
mod bridge;
mod cloud;
mod core;
mod engine;
mod performance;
mod platform;
mod preview;
mod retry;
mod schedule;
mod service;
mod store;
#[cfg(test)]
mod tests_integration;
mod tray;

#[cfg(feature = "validation")]
use std::path::PathBuf;
use std::{sync::Arc, time::Duration};
use store::Res;
fn service_run(stop: Arc<Control>) -> Res<()> {
    let dir = store::location()?;
    let _instance = platform::Instance::acquire(&dir)?;
    let (settings, warn) = store::load(&dir);
    if !warn.is_empty() {
        return Err(warn);
    }
    let mut scheduler = schedule::Schedule::new(settings.jobs.clone());
    let mut queue = queue::Queue::default();
    queue.options = settings.runtime;
    while !stop.cancelled() {
        let _ = queue.tick(&dir, &settings.jobs);
        if let Some((j, batch)) = scheduler.pop_batch_for(&queue) {
            let _ = queue.push_with_batch(j, None, batch);
        }
        std::thread::sleep(Duration::from_millis(if queue.empty() { 500 } else { 150 }));
    }
    queue.cancel_all();
    Ok(())
}
pub fn entry() {
    let mut args = std::env::args_os().skip(1).peekable();
    if args.peek().is_some_and(|a| a == "--service") {
        if service::dispatch(service_run).is_err() {
            std::process::exit(2)
        }
        return;
    }
    let dir = match store::location() {
        Ok(p) => p,
        Err(e) => {
            platform::notice(&e);
            return;
        }
    };
    let _instance = match platform::Instance::acquire(&dir) {
        Ok(i) => i,
        Err(e) => {
            if e == "FileFlow 已在运行" {
                if !args.peek().is_some_and(|a| a == "--autostart") {
                    tray::activate();
                }
            } else {
                platform::notice(&e);
            }
            return;
        }
    };
    #[allow(unused_mut)]
    let (mut width, mut height, mut scale) = (1150., 760., 0.);
    #[allow(unused_mut)]
    let mut capture = None;
    let mut launch = vec![];
    let mut autostart = false;
    let mut tray = false;
    while let Some(a) = args.next() {
        if a == "--autostart" {
            autostart = true;
            continue;
        }
        if a == "--tray" {
            tray = true;
            continue;
        }
        if a == "--capture" {
            #[cfg(feature = "validation")]
            {
                // 仅用于便携目录发布验证，不自动运行计划或改写设置。
                capture = args
                    .next()
                    .map(PathBuf::from)
                    .filter(|p| p.extension().is_some_and(|x| x == "png") && !p.exists());
                if capture.is_none() {
                    return;
                }
                let mut number = |fallback: f32| {
                    args.next()
                        .and_then(|x| x.to_str()?.parse::<f32>().ok())
                        .filter(|n| n.is_finite())
                        .unwrap_or(fallback)
                };
                width = number(width).clamp(800., 2400.);
                height = number(height).clamp(550., 1500.);
                scale = number(1.).clamp(1., 2.);
            }
            continue;
        }
        if !a.to_string_lossy().starts_with("--") && launch.len() < 2 {
            if let Ok(p) = std::path::absolute(a) {
                launch.push(p)
            }
        }
    }
    if let Err(e) = ui::launch(
        dir,
        launch,
        capture,
        [width, height],
        scale,
        autostart,
        tray,
    ) {
        platform::notice(&e)
    }
}
mod icon;
