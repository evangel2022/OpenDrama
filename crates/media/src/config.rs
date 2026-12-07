//! Worker 配置。

use std::time::Duration;

/// Worker 运行配置。
#[derive(Debug, Clone)]
pub struct WorkerConfig {
    /// Worker 标识（用于租约所有权）。
    pub worker_id: String,
    /// 轮询间隔。
    pub poll_interval: Duration,
    /// 同时处理的最大任务数。
    pub max_concurrency: usize,
    /// 租约时长。
    pub lease_duration: Duration,
    /// 单个任务处理超时。
    pub task_timeout: Duration,
    /// 临时工作目录根（**必须与持久化存储分离**）。
    pub work_root: std::path::PathBuf,
    /// 产物对象键前缀。
    pub artifact_prefix: String,
    /// 是否允许使用 MockProcessor（**仅测试/诊断**）。
    pub allow_mock_processor: bool,
}

impl Default for WorkerConfig {
    fn default() -> Self {
        Self {
            worker_id: format!("worker-{}", uuid::Uuid::new_v4().simple()),
            poll_interval: Duration::from_secs(2),
            max_concurrency: 2,
            lease_duration: Duration::from_secs(300),
            // 任务超时必须 <= 租约，否则任务可能在执行中失去租约。
            task_timeout: Duration::from_secs(240),
            work_root: std::env::temp_dir().join("opendrama-worker"),
            artifact_prefix: "hls".to_string(),
            allow_mock_processor: false,
        }
    }
}

impl WorkerConfig {
    /// 从环境变量读取（缺省使用 [`Default`]）。
    pub fn from_env() -> Self {
        let mut cfg = Self::default();

        if let Ok(v) = std::env::var("WORKER_ID") {
            if !v.trim().is_empty() {
                cfg.worker_id = v;
            }
        }
        if let Some(v) = env_u64("WORKER_POLL_INTERVAL_MS") {
            cfg.poll_interval = Duration::from_millis(v);
        }
        if let Some(v) = env_u64("WORKER_MAX_CONCURRENCY") {
            cfg.max_concurrency = v.clamp(1, 32) as usize;
        }
        if let Some(v) = env_u64("WORKER_LEASE_SECONDS") {
            cfg.lease_duration = Duration::from_secs(v.max(5));
        }
        if let Some(v) = env_u64("WORKER_TASK_TIMEOUT_SECONDS") {
            cfg.task_timeout = Duration::from_secs(v.max(1));
        }
        if let Ok(v) = std::env::var("WORKER_WORK_ROOT") {
            if !v.trim().is_empty() {
                cfg.work_root = std::path::PathBuf::from(v);
            }
        }
        if let Ok(v) = std::env::var("WORKER_ARTIFACT_PREFIX") {
            if !v.trim().is_empty() {
                cfg.artifact_prefix = v;
            }
        }
        cfg.allow_mock_processor = std::env::var("WORKER_ALLOW_MOCK_PROCESSOR")
            .map(|v| matches!(v.trim(), "1" | "true" | "TRUE" | "yes"))
            .unwrap_or(false);

        cfg
    }

    /// 校验配置。
    pub fn validate(&self) -> Result<(), String> {
        if self.worker_id.trim().is_empty() {
            return Err("worker_id must not be empty".into());
        }
        if self.max_concurrency == 0 {
            return Err("max_concurrency must be >= 1".into());
        }
        if self.lease_duration.is_zero() {
            return Err("lease_duration must be > 0".into());
        }
        if self.task_timeout > self.lease_duration {
            // 任务超时不应超过租约，否则任务可能在执行中失去租约。
            return Err("task_timeout must not exceed lease_duration".into());
        }
        Ok(())
    }
}

fn env_u64(key: &str) -> Option<u64> {
    std::env::var(key).ok()?.trim().parse::<u64>().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_is_valid() {
        assert!(WorkerConfig::default().validate().is_ok());
    }

    #[test]
    fn rejects_timeout_exceeding_lease() {
        let cfg = WorkerConfig {
            task_timeout: Duration::from_secs(600),
            lease_duration: Duration::from_secs(60),
            ..Default::default()
        };
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn rejects_zero_concurrency() {
        let cfg = WorkerConfig {
            max_concurrency: 0,
            ..Default::default()
        };
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn rejects_empty_worker_id() {
        let cfg = WorkerConfig {
            worker_id: "  ".into(),
            ..Default::default()
        };
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn mock_disabled_by_default() {
        assert!(
            !WorkerConfig::default().allow_mock_processor,
            "默认禁止 Mock 处理器"
        );
    }
}
