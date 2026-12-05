use crate::{
    heartbeat,
    issue_intake::{self, Draft, Failure, Report, Status},
    model::Run,
    process::STOP,
    store::Store,
};
use anyhow::{Result, ensure};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    fmt::Write,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::Instant,
};
use tiny_http::Method;
use uuid::Uuid;

const RECENT_RUNS: usize = 12;
const RETAINED_PREVIEWS: usize = 16;
const RETAINED_RESULTS: usize = 16;

#[derive(Default)]
pub(crate) struct Reporting {
    previews: VecDeque<(Uuid, String)>,
    active: Option<Submission>,
    results: VecDeque<(Uuid, Status)>,
    retry_delay: Option<(Instant, &'static str, u64)>,
}

struct Submission {
    id: Uuid,
    cancelled: Arc<AtomicBool>,
    worker: JoinHandle<Status>,
}

impl Reporting {
    pub(crate) fn handle(
        &mut self,
        store: &Store,
        method: &Method,
        path: &str,
        body: &[u8],
    ) -> Result<Value> {
        self.reap();
        match (method, path) {
            (&Method::Get, "/api/issue-report/diagnostics") => self.preview(store),
            (&Method::Post, "/api/issue-report") => self.start(serde_json::from_slice(body)?),
            (&Method::Post, "/api/issue-report/cancel") => {
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields, rename_all = "camelCase")]
                struct Cancel {
                    attempt_id: Uuid,
                }
                let Cancel { attempt_id } = serde_json::from_slice(body)?;
                if let Some(active) = self.active.as_ref().filter(|task| task.id == attempt_id) {
                    active.cancelled.store(true, Ordering::Relaxed);
                }
                Ok(json!({}))
            }
            (&Method::Get, path) if path.starts_with("/api/issue-report/status/") => {
                let id = Uuid::parse_str(path.trim_start_matches("/api/issue-report/status/"))?;
                let unavailable = Status::Failed(Failure::new(
                    "result_unavailable",
                    "The result is unavailable. Retry with the same details to check whether the report was received.",
                    0,
                ));
                let status = if self.active.as_ref().is_some_and(|active| active.id == id) {
                    &Status::Running
                } else {
                    self.results
                        .iter()
                        .find_map(|(key, value)| (*key == id).then_some(value))
                        .unwrap_or(&unavailable)
                };
                Ok(serde_json::to_value(status)?)
            }
            _ => anyhow::bail!("unknown report endpoint"),
        }
    }

    fn preview(&mut self, store: &Store) -> Result<Value> {
        let diagnostic = diagnostics(store).and_then(|text| {
            ensure!(
                text.len() <= issue_intake::MAX_LOGS,
                "diagnostics too large"
            );
            Ok(text)
        });
        let Ok(text) = diagnostic else {
            anyhow::bail!("Diagnostic preview is unavailable. You can still send the description.");
        };
        let id = Uuid::new_v4();
        let response = json!({"previewId": id, "text": &text});
        self.previews.push_back((id, text));
        if self.previews.len() > RETAINED_PREVIEWS {
            self.previews.pop_front();
        }
        Ok(response)
    }

    fn start(&mut self, draft: Draft) -> Result<Value> {
        if self.active.is_some() {
            return Ok(serde_json::to_value(Status::Failed(Failure::new(
                "submission_in_progress",
                "A report is already being submitted from this dashboard. Try again when it finishes.",
                0,
            )))?);
        }
        if let Some((started, error, seconds)) = self.retry_delay {
            let remaining = seconds.saturating_sub(started.elapsed().as_secs());
            if remaining > 0 {
                return Ok(serde_json::to_value(Status::Failed(Failure::new(
                    error,
                    "The report service asked Vardr to wait before starting another submission.",
                    remaining,
                )))?);
            }
            self.retry_delay = None;
        }
        let logs = draft
            .preview_id
            .filter(|_| draft.include_logs)
            .and_then(|id| {
                self.previews
                    .iter()
                    .find_map(|(key, text)| (*key == id).then(|| text.clone()))
            });
        let report = match Report::prepare(draft, logs) {
            Ok(report) => report,
            Err(error) => return Ok(serde_json::to_value(Status::Failed(error))?),
        };
        let cancelled = Arc::new(AtomicBool::new(false));
        let worker_cancelled = cancelled.clone();
        let worker = thread::Builder::new()
            .name("issue-intake".into())
            .spawn(move || {
                issue_intake::submit(&report, || {
                    worker_cancelled.load(Ordering::Relaxed) || STOP.load(Ordering::Relaxed)
                })
            })?;
        let id = Uuid::new_v4();
        self.active = Some(Submission {
            id,
            cancelled,
            worker,
        });
        Ok(json!({"state": "running", "attemptId": id}))
    }

    fn reap(&mut self) {
        if self
            .active
            .as_ref()
            .is_some_and(|task| task.worker.is_finished())
        {
            let Submission { id, worker, .. } = self.active.take().unwrap();
            let status = worker.join().unwrap_or_else(|_| {
                Status::Failed(Failure::new(
                    "result_unavailable",
                    "The submission stopped unexpectedly. Retry with the same details to check whether it was received.",
                    0,
                ))
            });
            if let Status::Failed(failure) = &status
                && let Some((error, seconds)) = failure.shared_retry_delay()
            {
                self.retry_delay = Some((Instant::now(), error, seconds));
            }
            self.results.push_back((id, status));
            if self.results.len() > RETAINED_RESULTS {
                self.results.pop_front();
            }
        }
    }
}

impl Drop for Reporting {
    fn drop(&mut self) {
        if let Some(active) = &self.active {
            active.cancelled.store(true, Ordering::Relaxed);
        }
    }
}

fn diagnostics(store: &Store) -> Result<String> {
    let scheduler = heartbeat::read(store)?;
    let scheduler_state = match (scheduler.running, scheduler.current()) {
        (true, Some(state)) if state.pid != 0 && state.errors.is_empty() => "running",
        (true, Some(state)) if state.pid != 0 => "running with errors",
        (true, _) => "running, health unavailable",
        (false, _) => "stopped",
    };
    let inventory = store.jobs()?;
    ensure!(inventory.errors.is_empty(), "job inventory incomplete");
    let total = inventory.jobs.len();
    let enabled = inventory.jobs.iter().filter(|job| job.enabled).count();
    let mut recent = Vec::new();
    for job in &inventory.jobs {
        recent.extend(
            store
                .runs(&job.id)?
                .iter()
                .filter_map(|run| RunDiagnostic::from_run(run).map(|data| (run.started_at, data)))
                .take(RECENT_RUNS),
        );
        recent.sort_unstable_by_key(|(started_at, _)| std::cmp::Reverse(*started_at));
        recent.truncate(RECENT_RUNS);
    }
    let mut text = format!(
        "Vardr {}\nOS: {}\nScheduler: {scheduler_state}\nJobs: {total} total, {enabled} enabled, {} paused\nRecent run outcomes (newest first):",
        issue_intake::version(),
        issue_intake::os(),
        total - enabled,
    );
    if recent.is_empty() {
        text.push_str("\nNone recorded");
    }
    for (_, run) in recent {
        write!(text, "\n- {} · {} ms", run.category, run.duration_ms)?;
        if let Some(code) = run.exit_code {
            write!(text, " · exit code {code}")?;
        }
    }
    Ok(text)
}

struct RunDiagnostic {
    category: &'static str,
    duration_ms: i64,
    exit_code: Option<u8>,
}

impl RunDiagnostic {
    fn from_run(run: &Run) -> Option<Self> {
        let duration_ms = (run.finished_at? - run.started_at)
            .num_milliseconds()
            .max(0);
        let category = match run.status.as_str() {
            "succeeded" => "Succeeded",
            "failed" => "Failed",
            "timed_out" => "Timed out",
            "interrupted" => "Interrupted",
            "dispatched" => "Dispatched",
            "dispatch_unknown" => "Dispatch outcome unknown",
            "skipped" => "Skipped",
            "stopped" => "Stopped",
            _ => "Unknown outcome",
        };
        let exit_code = match run.status.as_str() {
            "succeeded" => Some(0),
            // Legacy history stores process exit codes in this exact runner
            // message. Only emit the parsed number, never any original text.
            "failed" => run
                .error
                .as_deref()
                .and_then(|error| error.strip_prefix("process exited with exit status: "))
                .and_then(|code| code.parse().ok()),
            _ => None,
        };
        Some(Self {
            category,
            duration_ms,
            exit_code,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{model::Outcome, store::write_json};
    use chrono::{TimeDelta, Utc};
    use std::fs;

    #[test]
    fn diagnostic_preview_contains_only_the_allowlisted_values() {
        let home = tempfile::tempdir().unwrap();
        let store = Store::open(home.path().canonicalize().unwrap().join("data")).unwrap();
        let job = store
            .save(
                serde_json::from_value(json!({
                    "id": "private-job-id",
                    "name": "Private job name",
                    "purpose": "private purpose",
                    "cwd": "/Users/private-person/Documents",
                    "prompt": "private prompt",
                    "target": {
                        "type": "command",
                        "argv": ["/usr/bin/true", "private argument"],
                        "env": {"SECRET": "private environment"},
                    },
                    "schedule": {"type": "manual"},
                }))
                .unwrap(),
            )
            .unwrap();
        write_json(
            &store.root.join("service.json"),
            &json!({
                "updated_at": null, "pid": 0, "running": [],
                "errors": {"private-job-id": "private scheduler error"}
            }),
        )
        .unwrap();
        let start = Utc::now();
        for (index, (status, error)) in [
            ("failed", "process exited with exit status: 19"),
            (
                "failed",
                "process exited with exit status: 7 private free text",
            ),
            ("arbitrary private status", "private error"),
        ]
        .into_iter()
        .enumerate()
        {
            let time = start + TimeDelta::seconds(index as i64);
            let run = Run {
                id: format!("private-run-{index}"),
                job_id: job.id.clone(),
                job_revision: job.revision,
                started_at: time,
                finished_at: Some(time + TimeDelta::milliseconds(125)),
                status: status.into(),
                error: Some(error.into()),
                investigation: Some(Box::new(Outcome::failed("private investigation error"))),
                remote: Some(json!({"url":"https://private.remote.invalid?token=private"})),
            };
            store.record(&run).unwrap();
            let directory = store.run_dir(&job.id, &run.id).unwrap();
            fs::write(directory.join("output.log"), "private output").unwrap();
            fs::write(
                directory.join("investigation.log"),
                "private investigation log",
            )
            .unwrap();
        }
        let result = Reporting::default().preview(&store).unwrap();
        let text = result["text"].as_str().unwrap();
        assert_eq!(
            text,
            format!(
                "Vardr {}\nOS: {}\nScheduler: stopped\nJobs: 1 total, 1 enabled, 0 paused\nRecent run outcomes (newest first):\n- Unknown outcome · 125 ms\n- Failed · 125 ms\n- Failed · 125 ms · exit code 19",
                issue_intake::version(),
                issue_intake::os(),
            )
        );
    }
}
