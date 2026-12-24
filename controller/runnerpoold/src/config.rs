//! Controller configuration, read from a TOML file (see `runnerpoold.toml.example`).

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::Deserialize;

use crate::model::Kind;

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// Owner id written into every worker name this controller starts
    /// (`rp-w-<instance>-<pool>-<id>`). Workers without this id are never stopped or
    /// deregistered by this controller. Lower-case letter first, then up to 11 of [a-z0-9].
    pub instance: String,
    /// Repository for pools that do not name their own, `owner/name`.
    #[serde(default)]
    pub repo: Option<String>,
    /// One token for every repository in this file; it must cover all of them.
    #[serde(default = "default_token_file")]
    pub token_file: PathBuf,
    #[serde(default = "default_api_url")]
    pub api_url: String,
    /// Seconds between reconciliation passes.
    #[serde(default = "default_poll")]
    pub poll_interval_s: u64,
    /// The bash launcher (`controller/runnerpool`), used to start and stop worker units.
    #[serde(default = "default_launcher")]
    pub launcher: PathBuf,
    /// Directory for one-time JIT files handed to the launcher (root-only).
    #[serde(default = "default_secret_dir")]
    pub secret_dir: PathBuf,
    /// Query Windows free RAM with powershell.exe as an additional VM admission constraint.
    /// Off by default because WSL interop may be disabled; Linux MemAvailable is still used.
    #[serde(default)]
    pub windows_memory_telemetry: bool,
    pub budget: Budget,
    #[serde(default)]
    pub timeouts: Timeouts,
    #[serde(rename = "pool")]
    pub pools: Vec<Pool>,
}

/// Host-wide resource budget shared by every pool, and by workers this controller does not
/// own (for example ones started with `runnerpool spawn`).
#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Budget {
    pub cpus: u32,
    pub memory_mib: u64,
    #[serde(default = "default_memory_reserve")]
    pub memory_reserve_mib: u64,
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Timeouts {
    /// A worker whose runner is not online this long after its unit started is stopped.
    #[serde(default = "default_register")]
    pub register_s: u64,
    /// Optional maximum active job duration measured from GitHub's started_at.
    #[serde(default)]
    pub max_job_s: Option<u64>,
    /// Force termination of a busy job at max_job_s only when explicitly approved.
    #[serde(default)]
    pub force_max_job: bool,
    /// Idle workers above the pool's `min_idle` are retired after this long without demand.
    #[serde(default = "default_scale_in")]
    pub scale_in_idle_s: u64,
}

impl Default for Timeouts {
    fn default() -> Self {
        Timeouts {
            register_s: default_register(),
            max_job_s: None,
            force_max_job: false,
            scale_in_idle_s: default_scale_in(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Pool {
    /// Short pool name, part of every worker name. Lower-case letter first, then up to 7 of [a-z0-9].
    pub name: String,
    /// Repository this pool's workers register with and take jobs from; defaults to the
    /// top-level `repo`. Always set after [`Config::parse`]. To move a pool to another
    /// repository, rename it too: a worker's repository is known only through its pool name.
    #[serde(default)]
    pub repo: String,
    pub kind: Kind,
    /// Custom routing label assigned to this pool's runners; unique within the repository.
    pub label: String,
    /// Extra labels registered on this pool's runners and accepted in demand matching.
    /// Empty by default: a runner with only its custom label cannot be reached by a workflow
    /// that asks for `self-hosted`, `linux` or `x64` alone. Opt in per pool only after checking
    /// that no workflow outside the pool asks for a subset of these labels.
    #[serde(default)]
    pub capabilities: Vec<String>,
    /// Most workers of this pool at once, counting workers of its kind that belong to no
    /// configured pool. Workers of other pools count only against the budget.
    pub max: u32,
    /// Idle workers kept ready with no queued job.
    #[serde(default)]
    pub min_idle: u32,
    /// What one worker reserves from the budget.
    pub cpus: u32,
    pub memory_mib: u64,
}

fn default_token_file() -> PathBuf {
    "/etc/runnerpool/github.token".into()
}
fn default_api_url() -> String {
    "https://api.github.com".into()
}
fn default_poll() -> u64 {
    15
}
fn default_launcher() -> PathBuf {
    "/usr/local/sbin/runnerpool".into()
}
fn default_secret_dir() -> PathBuf {
    "/run/runnerpool".into()
}
fn default_register() -> u64 {
    300
}
fn default_scale_in() -> u64 {
    300
}
fn default_memory_reserve() -> u64 {
    4096
}

fn short_name(s: &str, max_tail: usize) -> bool {
    let mut c = s.chars();
    matches!(c.next(), Some('a'..='z'))
        && s.len() <= 1 + max_tail
        && c.all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit())
}

impl Config {
    pub fn load(path: &Path) -> Result<Config> {
        let text = std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        Config::parse(&text)
    }

    pub fn parse(text: &str) -> Result<Config> {
        let mut cfg: Config = toml::from_str(text).context("parsing config")?;
        cfg.resolve_repos()?;
        cfg.validate()?;
        Ok(cfg)
    }

    /// Gives every pool its repository, and one spelling per repository: GitHub ignores case,
    /// and two spellings would be observed, and served, twice.
    fn resolve_repos(&mut self) -> Result<()> {
        let mut seen: Vec<String> = Vec::new();
        for p in &mut self.pools {
            if p.repo.is_empty() {
                p.repo = match &self.repo {
                    Some(r) => r.clone(),
                    None => bail!("pool {}: no repo, and no top-level repo to default to", p.name),
                };
            }
            match seen.iter().find(|s| s.eq_ignore_ascii_case(&p.repo)) {
                Some(s) => p.repo = s.clone(),
                None => seen.push(p.repo.clone()),
            }
        }
        Ok(())
    }

    /// Every repository some pool serves, in config order, once each.
    pub fn repos(&self) -> Vec<&str> {
        let mut out: Vec<&str> = Vec::new();
        for p in &self.pools {
            if !out.contains(&p.repo.as_str()) {
                out.push(&p.repo);
            }
        }
        out
    }

    pub fn validate(&self) -> Result<()> {
        if !short_name(&self.instance, 11) {
            bail!("instance {:?}: a lower-case letter, then up to 11 of [a-z0-9]", self.instance);
        }
        for repo in self.repo.as_deref().into_iter().chain(self.repos()) {
            let parts: Vec<&str> = repo.split('/').collect();
            let ok = |s: &&str| {
                !matches!(*s, "" | "." | "..")
                    && s.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
            };
            if parts.len() != 2 || !parts.iter().all(ok) {
                bail!("repo {repo:?} must be owner/name");
            }
        }
        if self.poll_interval_s < 5 {
            bail!("poll_interval_s must be at least 5 (GitHub API rate limits)");
        }
        if self.pools.is_empty() {
            bail!("at least one [[pool]] is required");
        }
        let t = self.timeouts;
        if t.register_s == 0 || t.max_job_s == Some(0) {
            bail!("timeouts: register_s and an enabled max_job_s must be greater than zero");
        }
        if t.force_max_job && t.max_job_s.is_none() {
            bail!("force_max_job requires max_job_s");
        }
        let mut names = HashSet::new();
        let mut labels = HashSet::new();
        for p in &self.pools {
            if !short_name(&p.name, 7) {
                bail!("pool name {:?}: a lower-case letter, then up to 7 of [a-z0-9]", p.name);
            }
            if !names.insert(p.name.clone()) {
                bail!("duplicate pool name {:?}", p.name);
            }
            if p.label.is_empty() || p.label.contains(',') || p.label.contains(char::is_whitespace) {
                bail!("pool {}: label {:?} must be one non-empty label", p.name, p.label);
            }
            if !labels.insert((p.repo.clone(), p.label.to_ascii_lowercase())) {
                bail!("pool {}: label {:?} is used by another pool of {}", p.name, p.label, p.repo);
            }
            let mut capabilities = HashSet::new();
            for label in std::iter::once(&p.label).chain(p.capabilities.iter()) {
                if label.is_empty() || label.contains(',') || label.contains(char::is_whitespace) {
                    bail!("pool {}: invalid capability label {label:?}", p.name);
                }
                if !capabilities.insert(label.to_ascii_lowercase()) {
                    bail!("pool {}: duplicate capability label {label:?}", p.name);
                }
            }
            if p.max == 0 || p.min_idle > p.max {
                bail!("pool {}: need max > 0 and min_idle <= max", p.name);
            }
            if p.cpus == 0 || p.memory_mib == 0 {
                bail!("pool {}: cpus and memory_mib must be > 0", p.name);
            }
            if p.kind == Kind::Vm && p.memory_mib <= 128 {
                bail!("pool {}: VM memory_mib must exceed the 128 MiB VMM reserve", p.name);
            }
            if p.cpus > self.budget.cpus || p.memory_mib > self.budget.memory_mib {
                bail!("pool {}: one worker does not fit in the budget", p.name);
            }
        }
        Ok(())
    }

    pub fn pool(&self, name: &str) -> Option<&Pool> {
        self.pools.iter().find(|p| p.name == name)
    }

    pub fn registration_labels(&self, pool: &Pool) -> Vec<String> {
        std::iter::once(&pool.label).chain(pool.capabilities.iter()).cloned().collect()
    }

    pub fn job_matches(&self, pool: &Pool, job_labels: &[String]) -> bool {
        !job_labels.is_empty()
            && job_labels.iter().any(|label| label.eq_ignore_ascii_case(&pool.label))
            && job_labels.iter().all(|job_label| {
                job_label.eq_ignore_ascii_case(&pool.label)
                    || pool.capabilities.iter().any(|cap| cap.eq_ignore_ascii_case(job_label))
            })
    }

    /// Resource size of a worker of `kind` that this controller does not own: the largest
    /// pool of that kind, or the largest pool overall if none has that kind.
    pub fn foreign_size(&self, kind: Kind) -> (u32, u64) {
        let mut matching: Vec<&Pool> = self.pools.iter().filter(|p| p.kind == kind).collect();
        if matching.is_empty() {
            matching.extend(self.pools.iter());
        }
        (matching.iter().map(|p| p.cpus).max().unwrap_or(0), matching.iter().map(|p| p.memory_mib).max().unwrap_or(0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const OK: &str = r#"
instance = "p70a"
repo = "o/r"
[budget]
cpus = 6
memory_mib = 12288
memory_reserve_mib = 4096
[[pool]]
name = "ct"
kind = "container"
label = "runnerpool-exp"
capabilities = ["self-hosted", "linux", "x64"]
max = 2
cpus = 3
memory_mib = 5120
"#;

    #[test]
    fn parses_example_and_defaults() {
        let c = Config::parse(OK).unwrap();
        assert_eq!(c.poll_interval_s, 15);
        assert!(!c.windows_memory_telemetry, "Windows telemetry is opt-in");
        assert_eq!(c.timeouts.register_s, 300);
        assert_eq!(c.pools[0].kind, Kind::Container);
        let ex = include_str!("../runnerpoold.toml.example");
        Config::parse(ex).expect("example config parses");
        let windows = OK.replace("[budget]", "windows_memory_telemetry = true\n[budget]");
        assert!(Config::parse(&windows).unwrap().windows_memory_telemetry);
    }

    #[test]
    fn demand_requires_pool_label_and_all_other_requested_labels_to_be_supported() {
        let c = Config::parse(OK).unwrap();
        let p = &c.pools[0];
        let v = |xs: &[&str]| xs.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert!(c.job_matches(p, &v(&["self-hosted", "linux", "x64", "runnerpool-exp"])));
        assert!(c.job_matches(p, &v(&["RunnerPool-Exp"])));
        assert!(!c.job_matches(p, &v(&["self-hosted", "linux", "x64"])));
        assert!(!c.job_matches(p, &v(&["self-hosted", "linux", "x64", "runnerpool-exp", "gpu"])));
        assert!(!c.job_matches(p, &v(&[])));
    }

    #[test]
    fn capabilities_are_opt_in() {
        let bare = OK.replace("capabilities = [\"self-hosted\", \"linux\", \"x64\"]\n", "");
        let c = Config::parse(&bare).unwrap();
        let p = &c.pools[0];
        assert!(p.capabilities.is_empty(), "no extra labels unless configured");
        assert_eq!(c.registration_labels(p), ["runnerpool-exp"]);
        let v = |xs: &[&str]| xs.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert!(c.job_matches(p, &v(&["runnerpool-exp"])));
        assert!(!c.job_matches(p, &v(&["self-hosted", "runnerpool-exp"])), "not registered, so not demand");
    }

    #[test]
    fn registration_labels_include_custom_label_and_every_configured_capability() {
        let c = Config::parse(OK).unwrap();
        assert_eq!(c.registration_labels(&c.pools[0]), ["runnerpool-exp", "self-hosted", "linux", "x64"]);
    }

    #[test]
    fn rejects_bad_values() {
        for (from, to) in [
            ("instance = \"p70a\"", "instance = \"9bad\""),
            ("instance = \"p70a\"", "instance = \"has-dash\""),
            ("repo = \"o/r\"", "repo = \"nope\""),
            ("name = \"ct\"", "name = \"TooLongName\""),
            ("label = \"runnerpool-exp\"", "label = \"a,b\""),
            ("max = 2", "max = 0"),
            ("cpus = 3", "cpus = 7"),
        ] {
            assert!(Config::parse(&OK.replacen(from, to, 1)).is_err(), "{to} should be rejected");
        }
        let dup = format!(
            "{OK}\n[[pool]]\nname = \"vm\"\nkind = \"vm\"\nlabel = \"RUNNERPOOL-EXP\"\nmax = 1\ncpus = 3\nmemory_mib = 4224\n"
        );
        assert!(Config::parse(&dup).is_err(), "labels must differ, ignoring case");
        assert!(Config::parse(&format!("{OK}\nsurprise = 1\n")).is_err(), "unknown keys are rejected");
    }

    #[test]
    fn pools_can_name_their_own_repository() {
        let two = format!(
            "{OK}\n[[pool]]\nname = \"b\"\nrepo = \"o/two\"\nkind = \"container\"\nlabel = \"runnerpool-exp\"\nmax = 1\ncpus = 3\nmemory_mib = 5120\n"
        );
        let c = Config::parse(&two).expect("the same label is fine in another repository");
        assert_eq!(c.repos(), ["o/r", "o/two"]);
        assert_eq!(c.pools[0].repo, "o/r", "inherits the default");

        // Another spelling of the same repository is the same repository.
        assert!(Config::parse(&two.replace("o/two", "O/R")).is_err(), "label clash in one repository");
        let c = Config::parse(&two.replace("o/two", "O/R").replacen("runnerpool-exp", "other", 1)).unwrap();
        assert_eq!(c.repos(), ["o/r"]);

        assert!(Config::parse(&OK.replace("repo = \"o/r\"\n", "")).is_err(), "a pool with no repository");
        assert!(Config::parse(&two.replace("o/two", "o/../x")).is_err());
        assert!(Config::parse(&two.replace("o/two", "o/..")).is_err());
    }
}
