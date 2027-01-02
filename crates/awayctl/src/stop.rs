//! Ending a command that runs until it is told to stop.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};

/// How long a stop may go unseen while a command rests.
const LOOK_EVERY: Duration = Duration::from_millis(50);

/// A flag that SIGINT and SIGTERM clear.
pub fn running_until_signalled() -> Result<Arc<AtomicBool>> {
    let running = Arc::new(AtomicBool::new(true));
    let flag = Arc::clone(&running);
    ctrlc::set_handler(move || flag.store(false, Ordering::SeqCst))
        .context("failed to register SIGINT/SIGTERM handler")?;
    Ok(running)
}

/// Waits `pause`, or less when `running` is cleared.
pub fn rest(pause: Duration, running: &AtomicBool) {
    let until = Instant::now() + pause;
    while running.load(Ordering::SeqCst) {
        let left = until.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return;
        }
        std::thread::sleep(left.min(LOOK_EVERY));
    }
}
