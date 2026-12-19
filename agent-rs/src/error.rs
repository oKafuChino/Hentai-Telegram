use std::fmt;

#[derive(Debug, Clone)]
pub enum AgentError {
    Job {
        code: String,
        message: String,
        retryable: bool,
        delay: f64,
    },
    Cancelled,
    LeaseLost(String),
    DiskLow,
}

impl AgentError {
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

    pub fn code(&self) -> &str {
        match self {
            Self::Job { code, .. } => code,
            Self::Cancelled => "CANCELLED",
            Self::LeaseLost(_) => "LEASE_LOST",
            Self::DiskLow => "DISK_LOW",
        }
    }

    pub fn retryable(&self) -> bool {
        match self {
            Self::Job { retryable, .. } => *retryable,
            Self::DiskLow => true,
            Self::Cancelled | Self::LeaseLost(_) => false,
        }
    }

    pub fn delay(&self) -> f64 {
        match self {
            Self::Job { delay, .. } => *delay,
            _ => 0.0,
        }
    }
}

impl fmt::Display for AgentError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Job { message, .. } => write!(f, "{message}"),
            Self::Cancelled => write!(f, "任务已取消；已发布的文件保留"),
            Self::LeaseLost(msg) => write!(f, "{msg}"),
            Self::DiskLow => write!(f, "剩余磁盘空间不足，任务已暂停"),
        }
    }
}

impl std::error::Error for AgentError {}
