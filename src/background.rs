use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use chrono::{Duration as ChronoDuration, Utc};
use rand::Rng;
use serde_json::{Value, json};

use crate::config::Config;
use crate::db::Db;
use crate::ingest::{FingerprintSnapshot, IngestService};
use crate::persist;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdmissionResult {
    Accepted,
    Covered,
    Stopping,
}

impl AdmissionResult {
    pub fn as_str(&self) -> &'static str {
        match self {
            AdmissionResult::Accepted => "accepted",
            AdmissionResult::Covered => "covered",
            AdmissionResult::Stopping => "stopping",
        }
    }
}

#[derive(Debug, Clone)]
struct Job {
    rebuild: bool,
    fingerprint: Option<String>,
    fingerprint_complete: bool,
    repair_semantic: bool,
}

struct CoordState {
    running: bool,
    queued: bool,
    stopping: bool,
    work_ready: bool,
    message: String,
    last_result: Option<Value>,
    last_error: Option<String>,
    started_at: Option<String>,
    finished_at: Option<String>,
    retry_required: bool,
    retry_rebuild: bool,
    retry_repair_semantic: bool,
    retry_attempt: u32,
    retry_deadline: Option<Instant>,
    retry_at_iso: Option<String>,
    sync_error: Option<String>,
    last_successful_fingerprint: Option<String>,
    pending: Option<Job>,
    active: Option<Job>,
    sync_alive: bool,
    worker_alive: bool,
}

impl CoordState {
    fn new() -> Self {
        Self {
            running: false,
            queued: false,
            stopping: false,
            work_ready: true,
            message: "idle".into(),
            last_result: None,
            last_error: None,
            started_at: None,
            finished_at: None,
            retry_required: false,
            retry_rebuild: false,
            retry_repair_semantic: false,
            retry_attempt: 0,
            retry_deadline: None,
            retry_at_iso: None,
            sync_error: None,
            last_successful_fingerprint: None,
            pending: None,
            active: None,
            sync_alive: false,
            worker_alive: false,
        }
    }

    fn set_retry_deadline(&mut self, delay_secs: Option<f64>) {
        match delay_secs {
            None => {
                self.retry_deadline = None;
                self.retry_at_iso = None;
            }
            Some(secs) => {
                let dur = Duration::from_secs_f64(secs.max(0.0));
                self.retry_deadline = Some(Instant::now() + dur);
                self.retry_at_iso = Some(
                    (Utc::now() + ChronoDuration::milliseconds((secs * 1000.0) as i64))
                        .to_rfc3339(),
                );
            }
        }
    }

    fn schedule_retry(&mut self, cfg: &Config, job: &Job) {
        if self.stopping {
            return;
        }
        self.retry_required = true;
        self.retry_rebuild = self.retry_rebuild || job.rebuild;
        self.retry_repair_semantic = self.retry_repair_semantic || job.repair_semantic;
        self.retry_attempt += 1;
        if cfg.auto_sync {
            let delay = retry_delay(cfg, self.retry_attempt);
            self.set_retry_deadline(Some(delay));
        } else {
            self.set_retry_deadline(None);
        }
    }

    fn clear_retry(&mut self) {
        self.retry_required = false;
        self.retry_rebuild = false;
        self.retry_repair_semantic = false;
        self.retry_attempt = 0;
        self.set_retry_deadline(None);
    }

    fn merge_pending(&mut self, requested: Job) -> bool {
        let Some(ref mut pending) = self.pending else {
            self.pending = Some(requested);
            self.queued = true;
            return true;
        };
        let mut accepted = false;
        if requested.rebuild && !pending.rebuild {
            pending.rebuild = true;
            accepted = true;
        }
        if requested.repair_semantic && !pending.repair_semantic {
            pending.repair_semantic = true;
            accepted = true;
        }
        if requested.fingerprint.is_some() && requested.fingerprint != pending.fingerprint {
            pending.fingerprint = requested.fingerprint;
            pending.fingerprint_complete = requested.fingerprint_complete;
            accepted = true;
        } else if requested.fingerprint.is_some()
            && requested.fingerprint_complete != pending.fingerprint_complete
        {
            pending.fingerprint_complete = requested.fingerprint_complete;
            accepted = true;
        }
        self.queued = true;
        accepted
    }
}

fn lower_background_thread_priority() {
    #[cfg(target_os = "macos")]
    unsafe {
        // Keep background ingestion and ONNX embedding at Utility QoS so they never
        // starve foreground apps or interactive HTTP requests.
        libc::pthread_set_qos_class_self_np(libc::qos_class_t::QOS_CLASS_UTILITY, 0);
    }
}

fn retry_delay(cfg: &Config, attempt: u32) -> f64 {
    let exp = attempt.saturating_sub(1).min(30);
    let base = cfg.sync_retry_base.min(cfg.sync_retry_max);
    let raw = (base * (2.0f64.powi(exp as i32))).min(cfg.sync_retry_max);
    let jitter = 0.9 + 0.2 * rand::thread_rng().r#gen::<f64>();
    (raw * jitter).min(cfg.sync_retry_max)
}

#[derive(Default)]
struct WorkerHandles {
    ingest: Option<JoinHandle<()>>,
    sync: Option<JoinHandle<()>>,
}

pub struct BackgroundCoordinator {
    cfg: Config,
    db: Db,
    ingest: Arc<IngestService>,
    inner: Arc<(Mutex<CoordState>, Condvar)>,
    handles: Mutex<WorkerHandles>,
}

impl BackgroundCoordinator {
    pub fn new(cfg: Config, db: Db, ingest: Arc<IngestService>) -> Arc<Self> {
        Arc::new(Self {
            cfg,
            db,
            ingest,
            inner: Arc::new((Mutex::new(CoordState::new()), Condvar::new())),
            handles: Mutex::new(WorkerHandles::default()),
        })
    }

    pub fn start(self: &Arc<Self>, wait_for_http: bool) {
        self.ingest.mark_semantic_unverified();
        {
            let (lock, cvar) = &*self.inner;
            let mut st = lock.lock().unwrap();
            st.stopping = false;
            st.work_ready = !wait_for_http;
            cvar.notify_all();
        }
        self.ensure_worker();
        if self.cfg.auto_sync {
            let mut handles = self.handles.lock().unwrap();
            let needs_sync = handles.sync.as_ref().is_none_or(|h| h.is_finished());
            if needs_sync {
                let me = Arc::clone(self);
                handles.sync = Some(
                    thread::Builder::new()
                        .name("mark-sync".into())
                        .spawn(move || me.sync_loop())
                        .expect("spawn mark-sync"),
                );
            }
        } else {
            self.request_reindex(false, true, false);
        }
    }

    pub fn mark_http_ready(&self) {
        let (lock, cvar) = &*self.inner;
        let mut st = lock.lock().unwrap();
        if !st.work_ready {
            st.work_ready = true;
            cvar.notify_all();
        }
    }

    fn ensure_worker(self: &Arc<Self>) {
        let mut handles = self.handles.lock().unwrap();
        let needs_worker = handles.ingest.as_ref().is_none_or(|h| h.is_finished());
        if needs_worker {
            let me = Arc::clone(self);
            handles.ingest = Some(
                thread::Builder::new()
                    .name("mark-ingest".into())
                    .spawn(move || me.worker_loop())
                    .expect("spawn mark-ingest"),
            );
        }
    }

    fn admit_job(self: &Arc<Self>, mut requested: Job, manual: bool) -> AdmissionResult {
        let result = {
            let (lock, cvar) = &*self.inner;
            let mut st = lock.lock().unwrap();
            if st.stopping {
                return AdmissionResult::Stopping;
            }
            requested.rebuild = requested.rebuild || st.retry_rebuild;
            if st.pending.is_some() {
                let accepted = st.merge_pending(requested);
                if manual {
                    st.set_retry_deadline(None);
                }
                cvar.notify_all();
                if accepted {
                    AdmissionResult::Accepted
                } else {
                    AdmissionResult::Covered
                }
            } else if let Some(ref active) = st.active {
                let covers_rebuild = active.rebuild || !requested.rebuild;
                let covers_semantic = active.repair_semantic || !requested.repair_semantic;
                let covers_fp = requested.fingerprint.is_none()
                    || (requested.fingerprint == active.fingerprint
                        && (active.fingerprint_complete || !requested.fingerprint_complete));
                if covers_rebuild && covers_semantic && covers_fp {
                    if manual {
                        st.set_retry_deadline(None);
                    }
                    AdmissionResult::Covered
                } else {
                    st.merge_pending(requested);
                    if manual {
                        st.set_retry_deadline(None);
                    }
                    cvar.notify_all();
                    AdmissionResult::Accepted
                }
            } else {
                st.merge_pending(requested);
                if manual {
                    st.set_retry_deadline(None);
                }
                cvar.notify_all();
                AdmissionResult::Accepted
            }
        };
        if result == AdmissionResult::Accepted {
            self.ensure_worker();
        }
        result
    }

    pub fn request_reindex(
        self: &Arc<Self>,
        rebuild: bool,
        repair_semantic: bool,
        manual: bool,
    ) -> AdmissionResult {
        self.admit_job(
            Job {
                rebuild,
                fingerprint: None,
                fingerprint_complete: true,
                repair_semantic,
            },
            manual,
        )
    }

    pub fn request_semantic_repair(self: &Arc<Self>) -> AdmissionResult {
        let res = {
            let (lock, cvar) = &*self.inner;
            let mut st = lock.lock().unwrap();
            if st.stopping {
                return AdmissionResult::Stopping;
            }
            let job = Job {
                rebuild: false,
                fingerprint: None,
                fingerprint_complete: true,
                repair_semantic: true,
            };
            if st.active.is_some() {
                let accepted = st.merge_pending(job);
                cvar.notify_all();
                return if accepted {
                    AdmissionResult::Accepted
                } else {
                    AdmissionResult::Covered
                };
            }
            drop(st);
            self.admit_job(job, false)
        };
        if res == AdmissionResult::Accepted {
            self.ensure_worker();
        }
        res
    }

    pub fn status_snapshot(&self) -> Value {
        let (lock, _) = &*self.inner;
        let st = lock.lock().unwrap();
        json!({
            "running": st.running,
            "queued": st.queued,
            "stopping": st.stopping,
            "message": st.message,
            "last_result": st.last_result,
            "last_error": st.last_error,
            "started_at": st.started_at,
            "finished_at": st.finished_at,
            "retry_required": st.retry_required,
            "retry_attempt": st.retry_attempt,
            "retry_at": st.retry_at_iso,
            "sync_error": st.sync_error,
            "sync_worker_alive": st.sync_alive,
            "ingest_worker_alive": st.worker_alive,
        })
    }

    pub fn wait_for_idle(&self, timeout: Duration) -> bool {
        let (lock, cvar) = &*self.inner;
        let deadline = Instant::now() + timeout;
        let mut st = lock.lock().unwrap();
        while st.running || st.pending.is_some() {
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                return false;
            }
            let (guard, _) = cvar.wait_timeout(st, rem).unwrap();
            st = guard;
        }
        true
    }

    pub fn stop(&self) {
        {
            let (lock, cvar) = &*self.inner;
            let mut st = lock.lock().unwrap();
            st.stopping = true;
            st.work_ready = true;
            st.pending = None;
            st.queued = false;
            cvar.notify_all();
        }
        let (worker, sync) = {
            let mut h = self.handles.lock().unwrap();
            (h.ingest.take(), h.sync.take())
        };
        if let Some(t) = sync {
            let _ = t.join();
        }
        if let Some(t) = worker {
            let _ = t.join();
        }
        let (lock, cvar) = &*self.inner;
        let mut st = lock.lock().unwrap();
        st.running = false;
        st.queued = false;
        st.active = None;
        st.pending = None;
        st.clear_retry();
        cvar.notify_all();
    }

    fn worker_loop(self: Arc<Self>) {
        lower_background_thread_priority();
        let (lock, cvar) = &*self.inner;
        {
            let mut st = lock.lock().unwrap();
            st.worker_alive = true;
        }
        loop {
            let job = {
                let mut st = lock.lock().unwrap();
                while (!st.work_ready || st.pending.is_none()) && !st.stopping {
                    st = cvar.wait(st).unwrap();
                }
                if st.stopping {
                    st.worker_alive = false;
                    cvar.notify_all();
                    return;
                }
                let mut job = st.pending.take().unwrap();
                job.rebuild = job.rebuild || st.retry_rebuild;
                job.repair_semantic = job.repair_semantic || st.retry_repair_semantic;
                if st.retry_required {
                    st.set_retry_deadline(None);
                }
                st.active = Some(job.clone());
                st.running = true;
                st.queued = false;
                st.message = "Starting...".into();
                st.started_at = Some(Utc::now().to_rfc3339());
                st.finished_at = None;
                job
            };

            let inner_ref = Arc::clone(&self.inner);
            let progress = move |msg: &str| {
                let (l, _) = &*inner_ref;
                if let Ok(mut s) = l.lock() {
                    s.message = msg.to_string();
                }
            };

            match self.ingest.ingest_all(job.rebuild, true, Some(&progress)) {
                Ok(mut result) => {
                    let added = result.get("added").and_then(|v| v.as_u64()).unwrap_or(0);
                    let updated = result.get("updated").and_then(|v| v.as_u64()).unwrap_or(0);
                    let mut errors = result
                        .get("errors")
                        .and_then(|v| v.as_object())
                        .cloned()
                        .unwrap_or_default();

                    if job.repair_semantic
                        && !errors.contains_key("semantic_index")
                        && self.ingest.semantic_repair_needed().unwrap_or(false)
                        && !self.ingest.ensure_index_ready(Some(&progress))
                    {
                        let err = self
                            .ingest
                            .semantic_status(false)
                            .ok()
                            .and_then(|s| s.get("error").and_then(|e| e.as_str()).map(String::from))
                            .unwrap_or_else(|| "embedding failed".into());
                        errors.insert("semantic_index".into(), Value::String(err));
                    }

                    let observed_fp = result
                        .get("fingerprint")
                        .and_then(|v| v.as_str())
                        .map(String::from);
                    let observed_complete = result
                        .get("fingerprint_complete")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false);
                    let post_snapshot = self.ingest.sources_fingerprint_snapshot();
                    for (k, v) in &post_snapshot.errors {
                        errors.entry(k.clone()).or_insert_with(|| {
                            Value::String(format!("post-pass fingerprint: {v}"))
                        });
                        if let Ok(conn) = self.db.conn() {
                            let _ = persist::record_source_health(
                                &conn,
                                k,
                                &json!({"status": "error", "error": format!("Post-scan check: {v}")}),
                                None,
                            );
                        }
                    }

                    let fp_matches = observed_complete
                        && post_snapshot.errors.is_empty()
                        && observed_fp.as_deref() == Some(post_snapshot.value.as_str());
                    let complete_success = errors.is_empty() && fp_matches;
                    let mut msg = format!("Indexed {added} new, {updated} updated");
                    if !errors.is_empty() {
                        msg.push_str(&format!("; {} source error(s)", errors.len()));
                    }
                    if let Some(obj) = result.as_object_mut() {
                        obj.insert("errors".into(), Value::Object(errors.clone()));
                    }

                    let err_summary = errors
                        .iter()
                        .map(|(k, v)| format!("{k}: {}", v.as_str().unwrap_or("")))
                        .collect::<Vec<_>>()
                        .join("; ");

                    let mut st = lock.lock().unwrap();
                    if complete_success {
                        st.last_successful_fingerprint = Some(post_snapshot.value);
                        st.clear_retry();
                        st.last_error = None;
                    } else if !errors.is_empty() {
                        st.schedule_retry(&self.cfg, &job);
                        st.last_error = Some(err_summary);
                    } else if !st.stopping {
                        st.merge_pending(Job {
                            rebuild: false,
                            fingerprint: Some(post_snapshot.value),
                            fingerprint_complete: post_snapshot.errors.is_empty(),
                            repair_semantic: false,
                        });
                        msg.push_str("; source changed, follow-up queued");
                    }
                    st.last_result = Some(result);
                    st.message = msg;
                    st.active = None;
                    st.running = false;
                    st.queued = st.pending.is_some();
                    st.finished_at = Some(Utc::now().to_rfc3339());
                    cvar.notify_all();
                }
                Err(exc) => {
                    let mut st = lock.lock().unwrap();
                    st.schedule_retry(&self.cfg, &job);
                    let err = exc.to_string();
                    st.last_result = None;
                    st.message = format!("Error: {err}");
                    st.last_error = Some(err);
                    st.active = None;
                    st.running = false;
                    st.queued = st.pending.is_some();
                    st.finished_at = Some(Utc::now().to_rfc3339());
                    cvar.notify_all();
                }
            }
        }
    }

    fn sync_loop(self: Arc<Self>) {
        lower_background_thread_priority();
        let (lock, cvar) = &*self.inner;
        {
            let mut st = lock.lock().unwrap();
            st.sync_alive = true;
            while !st.work_ready && !st.stopping {
                st = cvar.wait(st).unwrap();
            }
            if st.stopping {
                st.sync_alive = false;
                return;
            }
        }

        let initial = self.ingest.sources_fingerprint_snapshot();
        self.admit_job(
            Job {
                rebuild: false,
                fingerprint: Some(initial.value),
                fingerprint_complete: initial.errors.is_empty(),
                repair_semantic: true,
            },
            false,
        );

        let mut pending_fp: Option<String> = None;
        loop {
            let stop_now = {
                let mut st = lock.lock().unwrap();
                if st.stopping {
                    st.sync_alive = false;
                    return;
                }
                let mut wait_dur = Duration::from_secs(self.cfg.sync_interval);
                if st.retry_required
                    && let Some(dl) = st.retry_deadline
                {
                    wait_dur = wait_dur.min(dl.saturating_duration_since(Instant::now()));
                }
                let (guard, _) = cvar.wait_timeout(st, wait_dur).unwrap();
                st = guard;
                st.stopping
            };
            if stop_now {
                let mut st = lock.lock().unwrap();
                st.sync_alive = false;
                return;
            }

            let snapshot: FingerprintSnapshot = self.ingest.sources_fingerprint_snapshot();
            let (synced_fp, retry_required, retry_due, retry_job) = {
                let mut st = lock.lock().unwrap();
                if st.stopping {
                    st.sync_alive = false;
                    return;
                }
                st.sync_error = None;
                let due =
                    st.retry_required && st.retry_deadline.is_some_and(|dl| Instant::now() >= dl);
                let job = if due {
                    st.set_retry_deadline(None);
                    Some(Job {
                        rebuild: st.retry_rebuild,
                        fingerprint: Some(snapshot.value.clone()),
                        fingerprint_complete: snapshot.errors.is_empty(),
                        repair_semantic: st.retry_repair_semantic,
                    })
                } else {
                    None
                };
                (
                    st.last_successful_fingerprint.clone(),
                    st.retry_required,
                    due,
                    job,
                )
            };

            if retry_due {
                if let Some(j) = retry_job {
                    self.admit_job(j, false);
                }
                pending_fp = None;
                continue;
            }
            if retry_required {
                pending_fp = None;
                continue;
            }
            if synced_fp.as_deref() == Some(snapshot.value.as_str()) {
                pending_fp = None;
                continue;
            }
            if pending_fp.as_deref() == Some(snapshot.value.as_str()) {
                pending_fp = None;
                self.admit_job(
                    Job {
                        rebuild: false,
                        fingerprint: Some(snapshot.value),
                        fingerprint_complete: snapshot.errors.is_empty(),
                        repair_semantic: false,
                    },
                    false,
                );
            } else {
                pending_fp = Some(snapshot.value);
            }
        }
    }
}
