class JobError(Exception):
    def __init__(self, code: str, message: str, retryable: bool = False, delay: float = 0):
        super().__init__(message)
        self.code = code
        self.retryable = retryable
        self.delay = delay


class Cancelled(JobError):
    def __init__(self):
        super().__init__("CANCELLED", "任务已取消；已发布的文件保留")


class DiskLow(JobError):
    def __init__(self):
        super().__init__("DISK_LOW", "剩余磁盘空间不足，任务已暂停")


class SubmissionSkippedError(ValueError):
    """Raised when a submission is skipped due to an existing active or completed task."""


class LeaseConflictError(RuntimeError):
    """Raised when a worker node operates on an expired, revoked, or mismatched task lease."""


class LeaseLostError(JobError):
    """Raised locally on a worker node when its task lease is lost or rejected by master."""

    def __init__(self, message: str = "节点租约已失效，停止当前任务"):
        super().__init__("LEASE_LOST", message, retryable=False)
