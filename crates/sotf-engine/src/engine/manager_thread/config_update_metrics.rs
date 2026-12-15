/// Metrics for config update operations
#[derive(Default, Debug, Clone, PartialEq, Eq)]
pub struct ConfigUpdateMetrics {
    /// Total number of update attempts
    pub total_updates: u64,
    /// Number of successful updates
    pub successful_updates: u64,
    /// Number of failed updates
    pub failed_updates: u64,
    /// Number of updates rejected (validation or queue full)
    pub rejected_updates: u64,
    /// Total time spent on updates (milliseconds)
    pub total_update_time_ms: u64,
    /// Maximum queue depth observed
    pub max_queue_depth: usize,
    /// Last update timestamp
    pub last_update_time: Option<std::time::Instant>,
}

impl ConfigUpdateMetrics {
    #[cfg(test)]
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn record_success(&mut self, duration: std::time::Duration) {
        self.total_updates += 1;
        self.successful_updates += 1;
        self.total_update_time_ms += duration.as_millis() as u64;
    }

    pub(crate) fn record_failure(&mut self) {
        self.total_updates += 1;
        self.failed_updates += 1;
    }

    pub(crate) fn record_rejection(&mut self) {
        self.rejected_updates += 1;
    }

    pub(crate) fn update_queue_depth(&mut self, depth: usize) {
        self.max_queue_depth = self.max_queue_depth.max(depth);
    }

    pub fn success_rate(&self) -> f64 {
        if self.total_updates == 0 {
            return 1.0;
        }
        self.successful_updates as f64 / self.total_updates as f64
    }

    pub fn avg_update_time_ms(&self) -> f64 {
        if self.successful_updates == 0 {
            return 0.0;
        }
        self.total_update_time_ms as f64 / self.successful_updates as f64
    }
}
