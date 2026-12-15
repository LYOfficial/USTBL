use crate::tasks::streams::desc::PDesc;
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::time::{Duration, Instant};
use tauri::AppHandle;

pub trait Sink {
  fn report_progress(
    &self,
    task_id: u32,
    task_group: Option<&str>,
    current: i64,
    total: i64,
    percentage: u32,
    estimated_time: Option<f64>,
    speed: f64,
  );
  fn report_completion(&self, task_id: u32, task_group: Option<&str>);
  fn report_stopped(&self, task_id: u32, task_group: Option<&str>);
  fn report_cancelled(&self, task_id: u32, task_group: Option<&str>);
  fn report_started(&self, task_id: u32, task_group: Option<&str>, total: i64);
  fn report_failed(&self, task_id: u32, task_group: Option<&str>, reason: String);
}

/// A short time window, independent of event cadence. A late tick includes
/// the whole gap; bytes already present on resume are never a speed sample.
pub(crate) struct TransferRate {
  samples: VecDeque<(Instant, u64)>,
}

impl TransferRate {
  pub(crate) fn new(bytes: u64) -> Self {
    Self {
      samples: VecDeque::from([(Instant::now(), bytes)]),
    }
  }

  pub(crate) fn sample(&mut self, now: Instant, bytes: u64) -> u64 {
    let (last, previous) = *self.samples.back().unwrap();
    if bytes < previous {
      self.samples.clear();
      self.samples.push_back((now, bytes));
      return 0;
    }
    while self.samples.len() > 1 && now.duration_since(self.samples[1].0) >= Duration::from_secs(2)
    {
      self.samples.pop_front();
    }
    let (start, base) = self.samples[0];
    let elapsed = now.duration_since(start);
    if now.duration_since(last) >= Duration::from_millis(100) {
      self.samples.push_back((now, bytes));
    }
    if elapsed < Duration::from_millis(200) {
      return 0;
    }
    ((bytes - base) as f64 / elapsed.as_secs_f64()).round() as u64
  }
}

pub struct Reporter<S: Sink> {
  total: i64,
  rate: TransferRate,
  sink: S,
}

impl<S> Reporter<S>
where
  S: Sink,
{
  pub fn new(total: i64, _interval: Duration, sink: S) -> Self {
    Self {
      total,
      rate: TransferRate::new(0),
      sink,
    }
  }

  pub fn set_total(&mut self, total: i64) {
    self.total = total;
  }

  #[allow(dead_code)]
  pub fn from_desc_interval<T: Clone + Serialize + for<'de> Deserialize<'de>>(
    desc: &PDesc<T>,
    _interval: &Duration,
    sink: S,
  ) -> Self {
    Self {
      total: desc.total,
      rate: TransferRate::new(desc.current.max(0) as u64),
      sink,
    }
  }
}

impl<S> Reporter<S>
where
  S: Sink,
{
  pub fn report_started(
    &mut self,
    task_id: u32,
    task_group: Option<&str>,
    total: i64,
    current: i64,
  ) {
    self.rate = TransferRate::new(current.max(0) as u64);
    self.sink.report_started(task_id, task_group, total);
  }

  pub fn report_stopped(&self, task_id: u32, task_group: Option<&str>) {
    self.sink.report_stopped(task_id, task_group);
  }

  pub fn report_cancelled(&self, task_id: u32, task_group: Option<&str>) {
    self.sink.report_cancelled(task_id, task_group);
  }

  pub fn report_completion(&self, task_id: u32, task_group: Option<&str>) {
    self.sink.report_completion(task_id, task_group);
  }

  pub fn report_progress(&mut self, task_id: u32, task_group: Option<&str>, current: i64) {
    let speed = self.rate.sample(Instant::now(), current.max(0) as u64);
    self.report_sample(task_id, task_group, current, speed, true);
  }

  pub(super) fn report_sample(
    &self,
    task_id: u32,
    task_group: Option<&str>,
    current: i64,
    speed: u64,
    estimate: bool,
  ) {
    let percentage = if self.total > 0 {
      (current as f64 / self.total as f64 * 100.0).round() as u32
    } else {
      0
    };

    let estimated_time = (estimate && speed > 0 && self.total > current)
      .then(|| (self.total - current) as f64 / speed as f64);

    self.sink.report_progress(
      task_id,
      task_group,
      current,
      self.total,
      percentage,
      estimated_time,
      speed as f64,
    );
  }

  pub fn report_failed(&self, task_id: u32, task_group: Option<&str>, reason: String) {
    self.sink.report_failed(task_id, task_group, reason);
  }
}

#[allow(dead_code)]
pub struct EventPayload {}

#[allow(dead_code)]
pub struct EventReporter {
  app: AppHandle,
  task_id: u32,
  total: i64,
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn rate_uses_elapsed_time_and_excludes_resumed_bytes_and_stale_intervals() {
    let mut rate = TransferRate::new(8000);
    let t = rate.samples[0].0;
    assert_eq!(rate.sample(t, 8000), 0);
    assert_eq!(rate.sample(t + Duration::from_millis(250), 8250), 1000);
    assert_eq!(rate.sample(t + Duration::from_millis(1500), 9500), 1000);
    assert_eq!(rate.sample(t + Duration::from_millis(3500), 9500), 0);
    assert_eq!(rate.sample(t + Duration::from_secs(4), 0), 0);
    assert_eq!(rate.sample(t + Duration::from_secs(7), 1500), 500);
  }
}
