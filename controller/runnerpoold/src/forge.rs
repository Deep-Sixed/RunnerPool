//! Where jobs come from and where runners register: GitHub Actions today. The controller
//! talks to it only through [`Forge`], so another job source (QuorumGit) can be added as a
//! second implementation without touching reconciliation.

use chrono::{DateTime, Utc};
use std::collections::HashSet;
use std::time::Duration;

use reqwest::StatusCode;
use serde::Deserialize;
use thiserror::Error;

use crate::model::{GhRunner, Secret};

#[derive(Debug, Error)]
pub enum ForgeError {
    /// The answer is incomplete or missing (network, 5xx, rate limit, bad page). The caller
    /// must treat the state as unknown.
    #[error("{0}")]
    Unavailable(String),
    /// GitHub refused to delete a runner because it is running a job.
    #[error("runner is busy")]
    Busy,
}

pub type ForgeResult<T> = Result<T, ForgeError>;

/// A one-time registration for one worker.
#[derive(Debug, Clone)]
pub struct Jit {
    pub runner_id: u64,
    pub encoded: Secret,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Deleted {
    Yes,
    /// Already gone: an ephemeral runner removes itself after its job.
    NotFound,
}

#[allow(async_fn_in_trait)]
pub trait Forge {
    /// Every runner registered with the repository. All pages or an error, never part.
    async fn runners(&self) -> ForgeResult<Vec<GhRunner>>;
    /// The labels of every queued job, across all queued and in-progress workflow runs.
    /// All queued and in-progress jobs across all pages, or an error.
    async fn jobs(&self) -> ForgeResult<Vec<ForgeJob>>;
    /// Registers a one-time runner named `name` with its complete configured label set.
    async fn register(&self, name: &str, labels: &[String]) -> ForgeResult<Jit>;
    /// Deletes a registration. A busy runner is refused with [`ForgeError::Busy`].
    async fn delete_runner(&self, id: u64) -> ForgeResult<Deleted>;
}

/// The GitHub REST API, repository scope.
pub struct GitHub {
    http: reqwest::Client,
    base: String,
    token: Secret,
}

const PER_PAGE: usize = 100;
const MAX_PAGES: usize = 20;

#[derive(Deserialize)]
struct RunnersPage {
    total_count: usize,
    runners: Vec<GhRunner>,
}
#[derive(Deserialize)]
struct RunsPage {
    total_count: usize,
    workflow_runs: Vec<Run>,
}
#[derive(Deserialize)]
struct Run {
    id: u64,
}
#[derive(Deserialize)]
struct JobsPage {
    total_count: usize,
    jobs: Vec<ApiJob>,
}
#[derive(Deserialize)]
struct ApiJob {
    status: String,
    labels: Vec<String>,
    runner_name: Option<String>,
    #[serde(default)]
    created_at: Option<DateTime<Utc>>,
    started_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForgeJob {
    pub run_id: Option<u64>,
    pub status: String,
    pub labels: Vec<String>,
    pub runner_name: Option<String>,
    pub created_at: Option<DateTime<Utc>>,
    pub started_at: Option<DateTime<Utc>>,
}
#[derive(Deserialize)]
struct JitResponse {
    runner: JitRunner,
    encoded_jit_config: String,
}
#[derive(Deserialize)]
struct JitRunner {
    id: u64,
}

fn unavailable(what: &str, e: impl std::fmt::Display) -> ForgeError {
    ForgeError::Unavailable(format!("{what}: {e}"))
}

impl GitHub {
    /// `api_url` is `https://api.github.com` (or a test server); `repo` is `owner/name`.
    pub fn new(api_url: &str, repo: &str, token: Secret) -> anyhow::Result<GitHub> {
        let http = reqwest::Client::builder()
            .user_agent(concat!("runnerpoold/", env!("CARGO_PKG_VERSION")))
            .timeout(Duration::from_secs(30))
            .connect_timeout(Duration::from_secs(10))
            .build()?;
        Ok(GitHub { http, base: format!("{}/repos/{repo}", api_url.trim_end_matches('/')), token })
    }

    fn req(&self, method: reqwest::Method, path: &str) -> reqwest::RequestBuilder {
        self.http
            .request(method, format!("{}{path}", self.base))
            .bearer_auth(self.token.expose())
            .header("Accept", "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2022-11-28")
    }

    async fn get_json<T: for<'de> Deserialize<'de>>(&self, path: &str) -> ForgeResult<T> {
        let resp = self.req(reqwest::Method::GET, path).send().await.map_err(|e| unavailable(path, e))?;
        let status = resp.status();
        if !status.is_success() {
            let limited = resp.headers().get("x-ratelimit-remaining").is_some_and(|v| v == "0");
            let why = if limited { "rate limited".to_string() } else { format!("HTTP {status}") };
            return Err(unavailable(path, why));
        }
        resp.json::<T>().await.map_err(|e| unavailable(path, e))
    }

    /// Reads every page of a list endpoint. Stops on a short page; fails if the items read
    /// do not add up to `total_count`, or past `MAX_PAGES`.
    async fn all_pages<P, T>(&self, path: &str, split: impl Fn(P) -> (usize, Vec<T>)) -> ForgeResult<Vec<T>>
    where
        P: for<'de> Deserialize<'de>,
    {
        let sep = if path.contains('?') { '&' } else { '?' };
        let mut all = Vec::new();
        for page in 1..=MAX_PAGES {
            let (total, items) = split(self.get_json(&format!("{path}{sep}per_page={PER_PAGE}&page={page}")).await?);
            let n = items.len();
            all.extend(items);
            if n < PER_PAGE {
                if all.len() < total {
                    return Err(unavailable(path, format!("read {} of {total} items", all.len())));
                }
                return Ok(all);
            }
        }
        Err(unavailable(path, format!("more than {MAX_PAGES} pages")))
    }
}

impl Forge for GitHub {
    async fn runners(&self) -> ForgeResult<Vec<GhRunner>> {
        self.all_pages("/actions/runners", |p: RunnersPage| (p.total_count, p.runners)).await
    }

    async fn jobs(&self) -> ForgeResult<Vec<ForgeJob>> {
        let mut jobs_out = Vec::new();
        let mut seen = HashSet::new();
        // `pending` too: a run that replaced another in its concurrency group can keep that status
        // with its jobs already queued. In the order a run moves through them, so that one
        // changing status between the listings is not missed; `seen` keeps it from counting twice.
        for status in ["pending", "queued", "in_progress"] {
            let runs = self
                .all_pages(&format!("/actions/runs?status={status}"), |p: RunsPage| (p.total_count, p.workflow_runs))
                .await?;
            for run in runs {
                if !seen.insert(run.id) {
                    continue;
                }
                let jobs = self
                    .all_pages(&format!("/actions/runs/{}/jobs?filter=latest", run.id), |p: JobsPage| {
                        (p.total_count, p.jobs)
                    })
                    .await?;
                jobs_out.extend(jobs.into_iter().map(|j| ForgeJob {
                    run_id: Some(run.id),
                    status: j.status,
                    labels: j.labels,
                    runner_name: j.runner_name,
                    created_at: j.created_at,
                    started_at: j.started_at,
                }));
            }
        }
        Ok(jobs_out)
    }

    async fn register(&self, name: &str, labels: &[String]) -> ForgeResult<Jit> {
        let body = serde_json::json!({
            "name": name, "runner_group_id": 1, "labels": labels, "work_folder": "_work"
        });
        let path = "/actions/runners/generate-jitconfig";
        let resp = self.req(reqwest::Method::POST, path).json(&body).send().await.map_err(|e| unavailable(path, e))?;
        if !resp.status().is_success() {
            return Err(unavailable(path, format!("HTTP {}", resp.status())));
        }
        let j: JitResponse = resp.json().await.map_err(|e| unavailable(path, e))?;
        Ok(Jit { runner_id: j.runner.id, encoded: Secret::new(j.encoded_jit_config) })
    }

    async fn delete_runner(&self, id: u64) -> ForgeResult<Deleted> {
        let path = format!("/actions/runners/{id}");
        let resp = self.req(reqwest::Method::DELETE, &path).send().await.map_err(|e| unavailable(&path, e))?;
        match resp.status() {
            s if s.is_success() => Ok(Deleted::Yes),
            StatusCode::NOT_FOUND => Ok(Deleted::NotFound),
            // GitHub answers 422 "still running a job" for a busy runner.
            StatusCode::UNPROCESSABLE_ENTITY => Err(ForgeError::Busy),
            s => Err(unavailable(&path, format!("HTTP {s}"))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::ApiJob;
    #[test]
    fn parses_job_runner_and_start_time() {
        let j: ApiJob = serde_json::from_str(r#"{"status":"in_progress","labels":["self-hosted","linux","x64","pool"],"runner_name":"rp-w-p70a-ct-12345678","started_at":"2026-12-20T10:00:00Z"}"#).unwrap();
        assert_eq!(j.runner_name.as_deref(), Some("rp-w-p70a-ct-12345678"));
        assert_eq!(j.started_at.unwrap().to_rfc3339(), "2026-12-20T10:00:00+00:00");
    }
}
