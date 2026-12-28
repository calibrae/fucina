use anyhow::Result;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex;
use tracing::{debug, warn};

use crate::client::ConnectClient;
use crate::proto::{LogRow, StepState, TaskResult, TaskState, Timestamp};

/// Attempts for a result-reporting RPC before giving up.
const REPORT_ATTEMPTS: usize = 5;

/// Retry a reporting RPC with exponential backoff.
///
/// Reporting the *verdict* is the one thing a runner must not lose to a
/// transient blip: Gitea restarting, a dropped keep-alive, a sleep/wake on the
/// Mac Minis. A single failed attempt used to abort the job and get it recorded
/// as a failure — see `report_completed`.
async fn with_retry<F, Fut, T>(what: &str, mut op: F) -> Result<T>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T>>,
{
    let mut delay = Duration::from_millis(500);
    let mut last: Option<anyhow::Error> = None;
    for attempt in 1..=REPORT_ATTEMPTS {
        match op().await {
            Ok(v) => return Ok(v),
            Err(e) => {
                warn!(
                    "{} attempt {}/{} failed: {:#}",
                    what, attempt, REPORT_ATTEMPTS, e
                );
                last = Some(e);
                if attempt < REPORT_ATTEMPTS {
                    tokio::time::sleep(delay).await;
                    delay = (delay * 2).min(Duration::from_secs(8));
                }
            }
        }
    }
    Err(last.expect("at least one attempt ran"))
}

/// Gitea answers `UpdateLog` with this once it has archived a task's log — it
/// means the log is already finalized, which is exactly the state `close_logs`
/// wants. Benign, so don't warn about it.
fn is_already_archived(e: &anyhow::Error) -> bool {
    let s = e.to_string();
    s.contains("log file has been archived") || s.contains("AlreadyExists")
}

/// Gitea encodes a task result either as the protobuf enum name or as its
/// numeric value, depending on which serializer answers; accept both.
fn state_is_cancelled(state: &serde_json::Value) -> bool {
    match state.get("result") {
        Some(serde_json::Value::String(s)) => {
            s == "RESULT_CANCELLED" || s.eq_ignore_ascii_case("cancelled")
        }
        Some(serde_json::Value::Number(n)) => n.as_i64() == Some(TaskResult::Cancelled as i64),
        _ => false,
    }
}

/// Fragments shorter than this are not masked: hiding every "1" or "on" in
/// a log would shred it and protect nothing worth protecting.
const MIN_MASK_LEN: usize = 4;

/// Secret values that must never reach a job log, each whole and line by
/// line, the way GitHub masks a multi-line secret. A step reads its log
/// line by line, so a private key shows up one line at a time.
#[derive(Default)]
pub struct Masker {
    /// Longest first, so a value is masked before a fragment of it.
    needles: Vec<String>,
}

impl Masker {
    pub fn new<'a>(secrets: impl IntoIterator<Item = &'a String>) -> Self {
        let mut needles: Vec<String> = Vec::new();
        for secret in secrets {
            for part in std::iter::once(secret.as_str()).chain(secret.lines()) {
                let part = part.trim();
                if part.chars().count() >= MIN_MASK_LEN && !needles.iter().any(|n| n == part) {
                    needles.push(part.to_string());
                }
            }
        }
        needles.sort_by_key(|n| std::cmp::Reverse(n.len()));
        Self { needles }
    }

    pub fn hits(&self, text: &str) -> bool {
        self.needles.iter().any(|n| text.contains(n.as_str()))
    }

    pub fn mask(&self, text: String) -> String {
        if !self.hits(&text) {
            return text;
        }
        let mut out = text;
        for n in &self.needles {
            if out.contains(n.as_str()) {
                out = out.replace(n.as_str(), "***");
            }
        }
        out
    }
}

/// Buffers log lines and reports task state back to Gitea
pub struct Reporter {
    client: Arc<ConnectClient>,
    task_id: i64,
    log_index: Arc<Mutex<i64>>,
    log_buffer: Arc<Mutex<Vec<LogRow>>>,
    masker: Masker,
}

impl Reporter {
    pub fn new(client: Arc<ConnectClient>, task_id: i64) -> Self {
        Self {
            client,
            task_id,
            log_index: Arc::new(Mutex::new(0)),
            log_buffer: Arc::new(Mutex::new(Vec::new())),
            masker: Masker::default(),
        }
    }

    /// Mask these secret values in every line this reporter sends.
    pub fn with_secrets<'a>(mut self, secrets: impl IntoIterator<Item = &'a String>) -> Self {
        self.masker = Masker::new(secrets);
        self
    }

    pub async fn log(&self, content: &str) {
        self.logf(content.to_string()).await;
    }

    /// Every log line passes through here, so this is where secrets are masked.
    pub async fn logf(&self, content: String) {
        let row = LogRow {
            time: Timestamp::now(),
            content: self.masker.mask(content),
        };
        self.log_buffer.lock().await.push(row);
    }

    /// Flush buffered logs to Gitea. Returns the new log index.
    pub async fn flush_logs(&self) -> Result<i64> {
        let rows: Vec<LogRow> = {
            let mut buf = self.log_buffer.lock().await;
            std::mem::take(&mut *buf)
        };
        if rows.is_empty() {
            return Ok(*self.log_index.lock().await);
        }

        let index = *self.log_index.lock().await;
        let count = rows.len() as i64;

        let resp = self
            .client
            .update_log(self.task_id, index, rows, false)
            .await?;

        let mut idx = self.log_index.lock().await;
        *idx = resp.ack_index.max(index + count);
        Ok(*idx)
    }

    /// Send the final log flush with `no_more=true`, finalizing the task's log.
    ///
    /// Gitea's `UpdateLog` handler short-circuits on `len(rows) == 0` *before*
    /// it honors `no_more` (routers/api/actions/runner/runner.go), so a bare
    /// empty `no_more=true` request never reaches the `TransferLogs` call that
    /// sets `log_in_storage` — the log is stranded in Gitea's `dbfs` forever
    /// (it stays viewable, but `dbfs_data` leaks and never moves to the storage
    /// backend). The fix, mirroring the official act_runner: make the final
    /// request carry at least one row, injecting an empty sentinel line when
    /// nothing is buffered. (Upstream fix: gitea PR #37631, ~v1.28 — drop the
    /// sentinel once every Gitea we target includes it.)
    pub async fn close_logs(&self) -> Result<()> {
        let mut rows: Vec<LogRow> = {
            let mut buf = self.log_buffer.lock().await;
            std::mem::take(&mut *buf)
        };
        if rows.is_empty() {
            rows.push(LogRow {
                time: Timestamp::now(),
                content: String::new(),
            });
        }
        let index = *self.log_index.lock().await;
        let count = rows.len() as i64;
        let resp = self
            .client
            .update_log(self.task_id, index, rows, true)
            .await?;
        let mut idx = self.log_index.lock().await;
        *idx = resp.ack_index.max(index + count);
        Ok(())
    }

    /// Report task state
    pub async fn update_state(&self, state: TaskState) -> Result<()> {
        with_retry("UpdateTask", || {
            self.client.update_task(state.clone(), HashMap::new())
        })
        .await?;
        Ok(())
    }

    /// Report task started
    pub async fn report_started(&self) -> Result<()> {
        self.update_state(TaskState {
            id: self.task_id,
            result: TaskResult::Unspecified,
            started_at: Some(Timestamp::now()),
            stopped_at: None,
            steps: vec![],
        })
        .await
    }

    /// Ask Gitea whether this task is still wanted.
    ///
    /// Gitea answers every `UpdateTask` with the authoritative task state, and
    /// a run superseded by a newer push (or cancelled by hand) comes back as
    /// `RESULT_CANCELLED`. Nothing else tells a runner its job was called off:
    /// without this a cancelled `mvn test` runs to completion, holding every
    /// core against the run that replaced it (giorno, capucine 434/435).
    ///
    /// Doubles as the liveness ping that keeps Gitea from reaping a long step
    /// as a zombie.
    ///
    /// Advisory and deliberately single-attempt — a blip must never interrupt
    /// a healthy job, so any error reads as "not cancelled".
    pub async fn poll_cancelled(&self) -> bool {
        let state = TaskState {
            id: self.task_id,
            result: TaskResult::Unspecified,
            started_at: None,
            stopped_at: None,
            steps: vec![],
        };
        match self.client.update_task(state, HashMap::new()).await {
            Ok(resp) => resp.state.as_ref().is_some_and(state_is_cancelled),
            Err(e) => {
                debug!("task {}: cancellation poll failed: {:#}", self.task_id, e);
                false
            }
        }
    }

    /// Report task completed. `outputs` carries the job's resolved
    /// `outputs:` block back to Gitea so downstream jobs see them in
    /// their `needs.<job>.outputs` context.
    ///
    /// Finalizing the log is best-effort and deliberately cannot fail the
    /// call. It used to run as `self.close_logs().await?`, which meant a
    /// transient `UpdateLog` error (observed live: Gitea 500 `log file has
    /// been archived`) propagated out of `execute()` and made the poller's
    /// catch-all record the task as FAILURE — a job whose every step exited 0,
    /// with `Exit code: 0` visible at the end of its own Gitea log, reported
    /// as failed. A log-finalization hiccup must never change the verdict.
    pub async fn report_completed(
        &self,
        result: TaskResult,
        steps: Vec<StepState>,
        mut outputs: HashMap<String, String>,
    ) -> Result<()> {
        // Like GitHub, a job output carrying a secret is dropped, not sent:
        // downstream jobs would get it in clear.
        let leaking: Vec<String> = outputs
            .iter()
            .filter(|(_, v)| self.masker.hits(v))
            .map(|(k, _)| k.clone())
            .collect();
        for k in leaking {
            outputs.remove(&k);
            self.logf(format!("⚠ Job output '{}' contains a secret — not sent", k))
                .await;
        }
        if let Err(e) = self.close_logs().await {
            if is_already_archived(&e) {
                debug!("task {}: log already archived by Gitea", self.task_id);
            } else {
                warn!(
                    "task {}: failed to finalize logs: {:#} — reporting {:?} anyway",
                    self.task_id, e, result
                );
            }
        }
        let state = TaskState {
            id: self.task_id,
            result,
            started_at: None,
            stopped_at: Some(Timestamp::now()),
            steps,
        };
        with_retry("UpdateTask", || {
            self.client.update_task(state.clone(), outputs.clone())
        })
        .await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn a_multi_line_secret_is_masked_line_by_line() {
        let key = "-----BEGIN OPENSSH PRIVATE KEY-----\nb3BlbnNzaC1rZXk\n-----END OPENSSH PRIVATE KEY-----\n".to_string();
        let m = Masker::new([&key]);
        // The log of dg-gestion CD #45, one line at a time.
        assert_eq!(
            m.mask("Identity file -----BEGIN OPENSSH PRIVATE KEY----- not accessible".into()),
            "Identity file *** not accessible"
        );
        assert_eq!(m.mask("b3BlbnNzaC1rZXk".into()), "***");
        assert_eq!(
            m.mask("+ echo b3BlbnNzaC1rZXk done".into()),
            "+ echo *** done"
        );
        assert_eq!(m.mask(key.clone()), "***\n");
        assert_eq!(m.mask("nothing secret here".into()), "nothing secret here");
    }

    #[test]
    fn short_fragments_are_left_alone_and_longest_wins() {
        let a = "on".to_string();
        let b = "hunter2".to_string();
        let c = "hunter2-extended".to_string();
        let m = Masker::new([&a, &b, &c]);
        assert_eq!(m.mask("turn on the lights".into()), "turn on the lights");
        assert_eq!(m.mask("pw=hunter2-extended".into()), "pw=***");
        assert_eq!(m.mask("pw=hunter2".into()), "pw=***");
        assert!(!Masker::default().hits("anything"));
    }

    #[test]
    fn cancellation_is_read_from_either_encoding() {
        let named = serde_json::json!({"id": "7", "result": "RESULT_CANCELLED"});
        let numeric = serde_json::json!({"id": "7", "result": 3});
        let lower = serde_json::json!({"result": "cancelled"});
        assert!(state_is_cancelled(&named));
        assert!(state_is_cancelled(&numeric));
        assert!(state_is_cancelled(&lower));
    }

    #[test]
    fn a_running_or_absent_result_is_not_cancellation() {
        // The common answers while a job is healthy must never abort it.
        assert!(!state_is_cancelled(
            &serde_json::json!({"result": "RESULT_UNSPECIFIED"})
        ));
        assert!(!state_is_cancelled(&serde_json::json!({"result": 0})));
        assert!(!state_is_cancelled(&serde_json::json!({"result": 1})));
        assert!(!state_is_cancelled(&serde_json::json!({})));
    }

    #[tokio::test(start_paused = true)]
    async fn retry_succeeds_after_transient_failures() {
        let calls = AtomicUsize::new(0);
        let out: Result<&str> = with_retry("Test", || {
            let n = calls.fetch_add(1, Ordering::SeqCst) + 1;
            async move {
                if n < 3 {
                    Err(anyhow::anyhow!("transient blip"))
                } else {
                    Ok("reported")
                }
            }
        })
        .await;
        assert_eq!(out.unwrap(), "reported");
        assert_eq!(calls.load(Ordering::SeqCst), 3);
    }

    #[tokio::test(start_paused = true)]
    async fn retry_gives_up_after_all_attempts() {
        let calls = AtomicUsize::new(0);
        let out: Result<()> = with_retry("Test", || {
            calls.fetch_add(1, Ordering::SeqCst);
            async { Err(anyhow::anyhow!("still down")) }
        })
        .await;
        assert!(out.is_err());
        assert_eq!(calls.load(Ordering::SeqCst), REPORT_ATTEMPTS);
    }

    #[tokio::test(start_paused = true)]
    async fn retry_returns_immediately_on_success() {
        let calls = AtomicUsize::new(0);
        let out: Result<u8> = with_retry("Test", || {
            calls.fetch_add(1, Ordering::SeqCst);
            async { Ok(7) }
        })
        .await;
        assert_eq!(out.unwrap(), 7);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn already_archived_is_recognised() {
        // the exact shape observed from Gitea on task 754
        let e = anyhow::anyhow!(
            "UpdateLog returned 500 Internal Server Error: {{\"code\":\"unknown\",\
             \"message\":\"rpc error: code = AlreadyExists desc = log file has been archived\"}}"
        );
        assert!(is_already_archived(&e));
        assert!(!is_already_archived(&anyhow::anyhow!("connection reset")));
    }
}
