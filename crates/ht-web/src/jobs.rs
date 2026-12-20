use ht_core::security::unix_now;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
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

#[derive(Clone)]
pub struct JobTracker {
    jobs: Arc<Mutex<HashMap<String, AdminJob>>>,
    order: Arc<Mutex<Vec<String>>>,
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
            jobs: Arc::new(Mutex::new(HashMap::new())),
            order: Arc::new(Mutex::new(Vec::new())),
            max_jobs,
        }
    }

    pub fn create(&self, kind: &str, user_id: i64, progress: &str) -> AdminJob {
        let now = unix_now();
        let job = AdminJob {
            id: Uuid::new_v4().simple().to_string(),
            kind: kind.to_string(),
            user_id,
            status: "RUNNING".to_string(),
            progress: progress.to_string(),
            result: None,
            error: None,
            created_at: now,
            updated_at: now,
        };
        let mut jobs = self.jobs.lock().unwrap();
        let mut order = self.order.lock().unwrap();
        jobs.insert(job.id.clone(), job.clone());
        order.push(job.id.clone());
        while jobs.len() > self.max_jobs {
            let remove_idx = order
                .iter()
                .position(|id| jobs.get(id).map(|j| j.status != "RUNNING").unwrap_or(true))
                .unwrap_or(0);
            let removed = order.remove(remove_idx);
            jobs.remove(&removed);
        }
        job
    }

    pub fn update_progress(&self, job_id: &str, progress: &str) {
        if let Some(j) = self.jobs.lock().unwrap().get_mut(job_id) {
            j.progress = progress.chars().take(300).collect();
            j.updated_at = unix_now();
        }
    }

    pub fn finish_ok(&self, job_id: &str, progress: &str, result: Value) {
        if let Some(j) = self.jobs.lock().unwrap().get_mut(job_id) {
            j.status = "COMPLETED".to_string();
            j.progress = progress.to_string();
            j.result = Some(result);
            j.updated_at = unix_now();
        }
    }

    pub fn finish_err(&self, job_id: &str, progress: &str, error: &str) {
        if let Some(j) = self.jobs.lock().unwrap().get_mut(job_id) {
            j.status = "FAILED".to_string();
            j.progress = progress.to_string();
            j.error = Some(error.to_string());
            j.updated_at = unix_now();
        }
    }

    pub fn get(&self, job_id: &str) -> Option<AdminJob> {
        self.jobs.lock().unwrap().get(job_id).cloned()
    }
}
