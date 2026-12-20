use std::fmt;

#[derive(Debug, Clone)]
pub enum JobError {
    Job {
        code: String,
        message: String,
        retryable: bool,
        delay: f64,
    },
    Cancelled,
    LeaseLost(String),
    LeaseConflict(String),
    DiskLow,
    SubmissionSkipped(String),
    Validation(String),
}

impl JobError {
    pub fn job(code: impl Into<String>, message: impl Into<String>, retryable: bool) -> Self {
        Self::Job {
            code: code.into(),
            message: message.into(),
            retryable,
            delay: 0.0,
        }
    }

    pub fn job_delay(
        code: impl Into<String>,
        message: impl Into<String>,
        retryable: bool,
        delay: f64,
    ) -> Self {
        Self::Job {
            code: code.into(),
            message: message.into(),
            retryable,
            delay,
        }
    }

    pub fn cancelled() -> Self {
        Self::Cancelled
    }

    pub fn disk_low() -> Self {
        Self::DiskLow
    }

    pub fn lease_lost(msg: impl Into<String>) -> Self {
        Self::LeaseLost(msg.into())
    }

    pub fn lease_conflict(msg: impl Into<String>) -> Self {
        Self::LeaseConflict(msg.into())
    }

    pub fn skipped(msg: impl Into<String>) -> Self {
        Self::SubmissionSkipped(msg.into())
    }

    pub fn validation(msg: impl Into<String>) -> Self {
        Self::Validation(msg.into())
    }

    pub fn code(&self) -> &str {
        match self {
            Self::Job { code, .. } => code,
            Self::Cancelled => "CANCELLED",
            Self::LeaseLost(_) => "LEASE_LOST",
            Self::LeaseConflict(_) => "LEASE_CONFLICT",
            Self::DiskLow => "DISK_LOW",
            Self::SubmissionSkipped(_) => "SUBMISSION_SKIPPED",
            Self::Validation(_) => "VALIDATION_ERROR",
        }
    }

    pub fn retryable(&self) -> bool {
        match self {
            Self::Job { retryable, .. } => *retryable,
            Self::DiskLow => true,
            _ => false,
        }
    }

    pub fn delay(&self) -> f64 {
        match self {
            Self::Job { delay, .. } => *delay,
            _ => 0.0,
        }
    }

    pub fn is_cancelled(&self) -> bool {
        matches!(self, Self::Cancelled)
    }

    pub fn is_lease_conflict(&self) -> bool {
        matches!(self, Self::LeaseConflict(_))
    }

    pub fn is_lease_lost(&self) -> bool {
        matches!(self, Self::LeaseLost(_))
    }

    pub fn is_skipped(&self) -> bool {
        matches!(self, Self::SubmissionSkipped(_))
    }
}

impl fmt::Display for JobError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Job { message, .. } => f.write_str(message),
            Self::Cancelled => f.write_str("任务已取消；已发布的文件保留"),
            Self::LeaseLost(msg) | Self::LeaseConflict(msg) => f.write_str(msg),
            Self::DiskLow => f.write_str("剩余磁盘空间不足，任务已暂停"),
            Self::SubmissionSkipped(msg) | Self::Validation(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for JobError {}
