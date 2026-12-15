use crate::tasks::streams::desc::{PDesc, PStatus};
use crate::tasks::streams::reporter::{Reporter, Sink};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::{
  atomic::{AtomicU64, Ordering},
  Arc,
};
use std::task::{Context, Waker};
use tokio::time::{interval, Duration, Interval, MissedTickBehavior};

/// Network traffic includes retries; file progress only includes the live
/// offset of each transfer. Verified files are counted by the caller instead.
#[derive(Default)]
pub struct DownloadCounters {
  pub received: AtomicU64,
  pub in_flight: AtomicU64,
}

pub(crate) struct Transfer {
  counters: Arc<DownloadCounters>,
  offset: u64,
}

impl Transfer {
  pub(crate) fn new(counters: Arc<DownloadCounters>) -> Self {
    Self {
      counters,
      offset: 0,
    }
  }

  fn update(&mut self, offset: u64, received: u64) {
    self
      .counters
      .received
      .fetch_add(received, Ordering::Relaxed);
    if offset >= self.offset {
      self
        .counters
        .in_flight
        .fetch_add(offset - self.offset, Ordering::Relaxed);
    } else {
      self
        .counters
        .in_flight
        .fetch_sub(self.offset - offset, Ordering::Relaxed);
    }
    self.offset = offset;
  }
}

impl Drop for Transfer {
  fn drop(&mut self) {
    self
      .counters
      .in_flight
      .fetch_sub(self.offset, Ordering::Relaxed);
  }
}

pub struct PHandle<S, P>
where
  S: Sink,
  P: Clone + Serialize + for<'de> Deserialize<'de>,
{
  pub interval: Interval,
  pub desc: PDesc<P>,
  pub path: PathBuf,
  pub reporter: Reporter<S>,
  pub waker: Option<Waker>,
  /// Shared by concurrent downloads belonging to a single owner-driven task.
  pub(crate) transfer: Option<Transfer>,
}

impl<S, P> PHandle<S, P>
where
  S: Sink,
  P: Clone + Serialize + for<'de> Deserialize<'de>,
{
  pub fn new(desc: PDesc<P>, duration: Duration, path: PathBuf, reporter: Reporter<S>) -> Self {
    let mut interval = interval(duration);
    interval.set_missed_tick_behavior(MissedTickBehavior::Skip);
    Self {
      interval,
      desc,
      path,
      reporter,
      waker: None,
      transfer: None,
    }
  }

  fn save(&self) {
    if let Err(error) = self.desc.save(&self.path) {
      log::error!("Could not persist task {}: {error}", self.desc.task_id);
    }
  }

  pub fn remove_saved(&self) {
    if let Err(error) = std::fs::remove_file(&self.path) {
      if error.kind() != std::io::ErrorKind::NotFound {
        log::error!(
          "Could not remove task journal {}: {error}",
          self.desc.task_id
        );
      }
    }
  }

  pub fn mark_stopped(&mut self) {
    self.desc.stop();
    self.save();
    self
      .reporter
      .report_stopped(self.desc.task_id, self.desc.task_group.as_deref());
  }

  pub fn mark_resumed(&mut self) {
    self.desc.resume();
    self.interval.reset();
    self.save();
    self.reporter.report_started(
      self.desc.task_id,
      self.desc.task_group.as_deref(),
      self.desc.total,
      self.desc.current,
    );

    // Wake up any waiting poll_next calls
    if let Some(waker) = self.waker.take() {
      waker.wake();
    }
  }

  pub fn mark_cancelled(&mut self) {
    self.desc.cancel();
    self.remove_saved();
    self
      .reporter
      .report_cancelled(self.desc.task_id, self.desc.task_group.as_deref());
  }

  pub fn mark_completed(&mut self) {
    self.desc.complete();
    self.remove_saved();
    self
      .reporter
      .report_completion(self.desc.task_id, self.desc.task_group.as_deref());
  }

  pub fn mark_started(&mut self) {
    self.desc.start();
    if let Some(transfer) = &mut self.transfer {
      transfer.update(self.desc.current.max(0) as u64, 0);
    }
    self.interval.reset();
    self.save();
    self.reporter.report_started(
      self.desc.task_id,
      self.desc.task_group.as_deref(),
      self.desc.total,
      self.desc.current,
    );
  }

  pub fn mark_failed(&mut self, reason: String) {
    self.desc.fail();
    self.save();
    self
      .reporter
      .report_failed(self.desc.task_id, self.desc.task_group.as_deref(), reason);
  }

  pub fn status(&self) -> &PStatus {
    &self.desc.status
  }

  pub fn store_waker(&mut self, waker: Waker) {
    self.waker = Some(waker);
  }

  pub fn set_total(&mut self, total: i64) {
    if total > self.desc.total {
      self.desc.total = total;
      self.save();
      self.reporter.set_total(total);
    }
  }

  /// Set an absolute value for owner-driven tasks such as a modpack install.
  pub fn set_current(&mut self, current: i64, speed: u64) {
    self.desc.current = current;
    // The owner persists the recoverable install state separately. In
    // particular, do not rewrite a task journal for every file committed.
    self.reporter.report_sample(
      self.desc.task_id,
      self.desc.task_group.as_deref(),
      self.desc.current,
      speed,
      false,
    );
  }

  pub fn report_progress(&mut self, cx: &mut Context<'_>, incr: i64) {
    self.desc.increment_progress(incr);
    if incr > 0 {
      if let Some(transfer) = &mut self.transfer {
        transfer.update(self.desc.current.max(0) as u64, incr as u64);
      }
    }
    if self.interval.poll_tick(cx).is_ready() {
      // Consuming the tick clears its waker. Re-arm it even if the body
      // stream stays pending indefinitely.
      let _ = self.interval.poll_tick(cx);
      self.save();
      self.reporter.report_progress(
        self.desc.task_id,
        self.desc.task_group.as_deref(),
        self.desc.current,
      );
    }
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn concurrent_retries_distinguish_traffic_from_live_offsets() {
    let counters = Arc::new(DownloadCounters::default());
    let mut a = Transfer::new(counters.clone());
    let mut b = Transfer::new(counters.clone());
    a.update(500, 0); // resume
    a.update(600, 100);
    b.update(200, 200);
    assert_eq!(counters.in_flight.load(Ordering::Relaxed), 800);
    b.update(0, 0); // fallback ignored Range
    b.update(50, 50);
    assert_eq!(counters.in_flight.load(Ordering::Relaxed), 650);
    drop(a);
    assert_eq!(counters.in_flight.load(Ordering::Relaxed), 50);
    drop(b);
    assert_eq!(counters.in_flight.load(Ordering::Relaxed), 0);
    assert_eq!(counters.received.load(Ordering::Relaxed), 350);
  }
}
