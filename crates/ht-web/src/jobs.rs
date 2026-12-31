use ht_core::security::unix_now;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use uuid::Uuid;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AdminJob {
    pub id: String,
    pub kind: String,
    pub user_id: i64,
    pub status: String,
    pub progress: String,
    pub result: Option<Value>,
    pub error: Option<String>,
    pub created_at: f64,
    pub updated_at: f64,
}

struct JobStore {
    jobs: HashMap<String, AdminJob>,
    order: VecDeque<String>,
}

#[derive(Clone)]
pub struct JobTracker {
    store: Arc<Mutex<JobStore>>,
    max_jobs: usize,
}

impl Default for JobTracker {
    fn default() -> Self {
        Self::new(100)
    }
}

impl JobTracker {
    pub fn new(max_jobs: usize) -> Self {
        Self {
            store: Arc::new(Mutex::new(JobStore {
                jobs: HashMap::new(),
                order: VecDeque::new(),
            })),
            max_jobs: max_jobs.max(1),
        }
    }

    pub fn create(&self, kind: &str, user_id: i64, progress: &str) -> AdminJob {
        let now = unix_now();
        let job = AdminJob {
            id: Uuid::new_v4().simple().to_string(),
            kind: kind.to_string(),
            user_id,
            status: "RUNNING".to_string(),
            progress: progress.chars().take(300).collect(),
            result: None,
            error: None,
            created_at: now,
            updated_at: now,
        };
        let mut st = self.store.lock().unwrap_or_else(|e| e.into_inner());
        st.jobs.insert(job.id.clone(), job.clone());
        st.order.push_back(job.id.clone());
        while st.jobs.len() > self.max_jobs {
            let Some(remove_idx) = st.order.iter().position(|id| {
                st.jobs
                    .get(id)
                    .map(|j| j.status != "RUNNING")
                    .unwrap_or(true)
            }) else {
                // Keep all active jobs rather than evicting a running one.
                break;
            };
            if let Some(removed) = st.order.remove(remove_idx) {
                st.jobs.remove(&removed);
            }
        }
        job
    }

    pub fn update_progress(&self, job_id: &str, progress: &str) {
        let mut st = self.store.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(j) = st.jobs.get_mut(job_id) {
            j.progress = progress.chars().take(300).collect();
            j.updated_at = unix_now();
        }
    }

    pub fn finish_ok(&self, job_id: &str, progress: &str, result: Value) {
        let mut st = self.store.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(j) = st.jobs.get_mut(job_id) {
            j.status = "COMPLETED".to_string();
            j.progress = progress.chars().take(300).collect();
            j.result = Some(result);
            j.updated_at = unix_now();
        }
    }

    pub fn finish_err(&self, job_id: &str, progress: &str, error: &str) {
        let mut st = self.store.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(j) = st.jobs.get_mut(job_id) {
            j.status = "FAILED".to_string();
            j.progress = progress.chars().take(300).collect();
            j.error = Some(error.chars().take(1000).collect());
            j.updated_at = unix_now();
        }
    }

    pub fn get(&self, job_id: &str) -> Option<AdminJob> {
        self.store
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .jobs
            .get(job_id)
            .cloned()
    }

    pub fn try_create_exclusive(&self, kind: &str, user_id: i64, progress: &str) -> Option<AdminJob> {
        let now = unix_now();
        let mut st = self.store.lock().unwrap_or_else(|e| e.into_inner());
        if st.jobs.values().any(|j| j.kind == kind && j.status == "RUNNING") {
            return None;
        }
        let job = AdminJob {
            id: Uuid::new_v4().simple().to_string(),
            kind: kind.to_string(),
            user_id,
            status: "RUNNING".to_string(),
            progress: progress.chars().take(300).collect(),
            result: None,
            error: None,
            created_at: now,
            updated_at: now,
        };
        st.jobs.insert(job.id.clone(), job.clone());
        st.order.push_back(job.id.clone());
        while st.jobs.len() > self.max_jobs {
            let Some(remove_idx) = st.order.iter().position(|id| {
                st.jobs
                    .get(id)
                    .map(|j| j.status != "RUNNING")
                    .unwrap_or(true)
            }) else {
                break;
            };
            if let Some(removed) = st.order.remove(remove_idx) {
                st.jobs.remove(&removed);
            }
        }
        Some(job)
    }
}
