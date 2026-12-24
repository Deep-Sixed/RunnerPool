//! Controller configuration, read from a TOML file (see `runnerpoold.toml.example`).

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::Deserialize;

use crate::model::{ColabShape, Kind};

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
    /// Optional Google Colab CPU overflow backend settings. Required when any pool uses `kind = "colab"`.
    #[serde(default)]
    pub colab: Option<ColabConfig>,
    #[serde(rename = "pool")]
    pub pools: Vec<Pool>,
}

/// Optional Google Colab CPU overflow backend configuration.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ColabConfig {
    /// Root-owned 0400/0600 Google OAuth2 `authorized_user` JSON file (stays on host; never enters VMs).
    #[serde(default = "default_colab_credentials_file")]
    pub credentials_file: PathBuf,
    /// Strictly positive CCU balance floor: below this, new Colab provisioning fails closed so
    /// the account never exhausts paid compute units and reverts to free-tier restrictions.
    #[serde(default = "default_colab_min_compute_units")]
    pub min_compute_units: f64,
    /// Safety ceiling on concurrent Colab runtimes owned by this controller (never a target).
    #[serde(default = "default_colab_max_runtimes")]
    pub max_runtimes: u32,
    /// Unassign an owned Colab runtime after this many seconds with zero live workers.
    #[serde(default = "default_colab_idle_drain_s")]
    pub idle_drain_s: u64,
    /// Stop placing new workers onto a runtime past this age and drain it once its active jobs finish.
    #[serde(default = "default_colab_max_runtime_s")]
    pub max_runtime_s: u64,
    /// Circuit-breaker pause (seconds) on allocation refusal (HTTP 503/412). Assigns use zero retries.
    #[serde(default = "default_colab_throttle_cooldown_s")]
    pub throttle_cooldown_s: u64,
    /// Durable 0600 JSON mapping owned Colab endpoints <-> workers (personal browser sessions are untouched).
    #[serde(default = "default_colab_state_file")]
    pub state_file: PathBuf,
    /// Colab Tunnel API origin (overridden in tests).
    #[serde(default = "default_colab_domain")]
    pub domain: String,
    /// Google OAuth2 token endpoint (overridden in tests).
    #[serde(default = "default_colab_token_url")]
    pub token_url: String,
    /// Executable invoked inside each `rp-c-*` systemd supervisor unit.
    #[serde(default = "default_colab_worker_helper")]
    pub worker_helper: PathBuf,
    /// GitHub Actions runner version unpacked once into `/opt/runner-template` on each runtime.
    #[serde(default = "default_colab_runner_version")]
    pub runner_version: String,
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
    /// Idle workers kept ready with no queued job. Must be 0 for `kind = "colab"`.
    #[serde(default)]
    pub min_idle: u32,
    /// What one local worker reserves from the host budget (`0` for `kind = "colab"`).
    #[serde(default)]
    pub cpus: u32,
    #[serde(default)]
    pub memory_mib: u64,
    /// Colab CPU runtime shape (`standard` or `highmem`). Only valid for `kind = "colab"`.
    #[serde(default)]
    pub shape: Option<ColabShape>,
    /// Maximum disposable UID-isolated workers packed onto one Colab runtime.
    /// Defaults to 2 for `standard` and 4 for `highmem`. Only valid for `kind = "colab"`.
    #[serde(default)]
    pub workers_per_runtime: Option<u32>,
}

impl Pool {
    pub fn colab_shape(&self) -> ColabShape {
        self.shape.unwrap_or_default()
    }

    pub fn colab_workers_per_runtime(&self) -> u32 {
        self.workers_per_runtime.unwrap_or_else(|| self.colab_shape().default_workers_per_runtime())
    }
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
fn default_colab_credentials_file() -> PathBuf {
    "/etc/runnerpool/colab-adc.json".into()
}
fn default_colab_min_compute_units() -> f64 {
    50.0
}
fn default_colab_max_runtimes() -> u32 {
    4
}
fn default_colab_idle_drain_s() -> u64 {
    180
}
fn default_colab_max_runtime_s() -> u64 {
    28_800
}
fn default_colab_throttle_cooldown_s() -> u64 {
    1800
}
fn default_colab_state_file() -> PathBuf {
    "/run/runnerpool/colab-runtimes.json".into()
}
fn default_colab_domain() -> String {
    "https://colab.research.google.com".into()
}
fn default_colab_token_url() -> String {
    "https://oauth2.googleapis.com/token".into()
}
fn default_colab_worker_helper() -> PathBuf {
    "/usr/local/sbin/runnerpool-colab-worker".into()
}
fn default_colab_runner_version() -> String {
    "2.339.1".into()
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
        if let Some(c) = &self.colab {
            if !c.min_compute_units.is_finite() || c.min_compute_units <= 0.0 {
                bail!("colab.min_compute_units must be a finite number > 0 (paid balance floor)");
            }
            if c.max_runtimes == 0 {
                bail!("colab.max_runtimes must be >= 1");
            }
            if c.max_runtime_s < 60 {
                bail!("colab.max_runtime_s must be at least 60 seconds");
            }
            if c.throttle_cooldown_s < 30 {
                bail!("colab.throttle_cooldown_s must be at least 30 seconds");
            }
            if c.runner_version.is_empty()
                || !c.runner_version.chars().all(|ch| ch.is_ascii_digit() || ch == '.')
            {
                bail!("colab.runner_version {:?} must be a numeric version like 2.339.1", c.runner_version);
            }
        }
        let mut names = HashSet::new();
        // Within one repository, a routing label may belong to at most one local pool
        // (container/vm) and at most one Colab overflow pool with matching capability labels.
        let mut local_labels: HashMap<(String, String), BTreeSet<String>> = HashMap::new();
        let mut colab_labels: HashMap<(String, String), BTreeSet<String>> = HashMap::new();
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
            let mut capabilities = BTreeSet::new();
            for label in std::iter::once(&p.label).chain(p.capabilities.iter()) {
                if label.is_empty() || label.contains(',') || label.contains(char::is_whitespace) {
                    bail!("pool {}: invalid capability label {label:?}", p.name);
                }
                if !capabilities.insert(label.to_ascii_lowercase()) {
                    bail!("pool {}: duplicate capability label {label:?}", p.name);
                }
            }
            let key = (p.repo.clone(), p.label.to_ascii_lowercase());
            if p.kind == Kind::Colab {
                if self.colab.is_none() {
                    bail!("pool {}: kind = \"colab\" requires a [colab] configuration section", p.name);
                }
                if colab_labels.insert(key.clone(), capabilities.clone()).is_some() {
                    bail!("pool {}: label {:?} is already used by another colab pool of {}", p.name, p.label, p.repo);
                }
                if let Some(local_caps) = local_labels.get(&key) {
                    if *local_caps != capabilities {
                        bail!(
                            "pool {}: colab overflow pool sharing label {:?} with a local pool of {} must declare identical capabilities",
                            p.name,
                            p.label,
                            p.repo
                        );
                    }
                }
                if p.min_idle != 0 {
                    bail!("pool {}: min_idle must be 0 for kind = \"colab\" (no idle CCU burn)", p.name);
                }
                if p.cpus != 0 || p.memory_mib != 0 {
                    bail!("pool {}: cpus and memory_mib must be 0/omitted for kind = \"colab\"", p.name);
                }
                if let Some(w) = p.workers_per_runtime {
                    if w == 0 || w > 16 {
                        bail!("pool {}: workers_per_runtime must be between 1 and 16", p.name);
                    }
                }
            } else {
                if local_labels.insert(key.clone(), capabilities.clone()).is_some() {
                    bail!("pool {}: label {:?} is used by another local pool of {}", p.name, p.label, p.repo);
                }
                if let Some(colab_caps) = colab_labels.get(&key) {
                    if *colab_caps != capabilities {
                        bail!(
                            "pool {}: local pool sharing label {:?} with a colab overflow pool of {} must declare identical capabilities",
                            p.name,
                            p.label,
                            p.repo
                        );
                    }
                }
                if p.shape.is_some() || p.workers_per_runtime.is_some() {
                    bail!("pool {}: shape and workers_per_runtime are only valid for kind = \"colab\"", p.name);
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
            if p.max == 0 || p.min_idle > p.max {
                bail!("pool {}: need max > 0 and min_idle <= max", p.name);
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
    /// pool of that kind, or the largest pool overall if none has that kind. Remote Colab
    /// workers consume no host CPU/RAM budget.
    pub fn foreign_size(&self, kind: Kind) -> (u32, u64) {
        if kind == Kind::Colab {
            return (0, 0);
        }
        let mut matching: Vec<&Pool> = self.pools.iter().filter(|p| p.kind == kind).collect();
        if matching.is_empty() {
            matching.extend(self.pools.iter().filter(|p| p.kind.is_local()));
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

    #[test]
    fn colab_overflow_config_and_validation() {
        let with_colab = format!(
            "{OK}\n[colab]\nmin_compute_units = 50.0\nmax_runtimes = 3\n[[pool]]\nname = \"cb\"\nkind = \"colab\"\nlabel = \"runnerpool-exp\"\ncapabilities = [\"self-hosted\", \"linux\", \"x64\"]\nmax = 8\n"
        );
        let c = Config::parse(&with_colab).expect("local + colab overflow may share a label");
        assert_eq!(c.pools[1].kind, Kind::Colab);
        assert_eq!(c.pools[1].colab_shape(), ColabShape::Standard);
        assert_eq!(c.pools[1].colab_workers_per_runtime(), 2);
        assert_eq!(c.foreign_size(Kind::Colab), (0, 0));

        // High-RAM shape defaults to 4 workers/runtime.
        let hm = with_colab.replace("max = 8", "max = 8\nshape = \"highmem\"");
        let c_hm = Config::parse(&hm).unwrap();
        assert_eq!(c_hm.pools[1].colab_shape(), ColabShape::HighMem);
        assert_eq!(c_hm.pools[1].colab_workers_per_runtime(), 4);

        // Missing [colab] section rejected.
        let no_section = format!("{OK}\n[[pool]]\nname = \"cb\"\nkind = \"colab\"\nlabel = \"runnerpool-cb\"\nmax = 2\n");
        assert!(Config::parse(&no_section).is_err());

        // Mismatched capabilities on shared label rejected.
        let bad_caps = with_colab.replace("capabilities = [\"self-hosted\", \"linux\", \"x64\"]\nmax = 8", "max = 8");
        assert!(Config::parse(&bad_caps).is_err());

        // Two colab pools on same label rejected.
        let dup_cb = format!(
            "{with_colab}\n[[pool]]\nname = \"cb2\"\nkind = \"colab\"\nlabel = \"runnerpool-exp\"\ncapabilities = [\"self-hosted\", \"linux\", \"x64\"]\nmax = 4\n"
        );
        assert!(Config::parse(&dup_cb).is_err());

        // Non-zero min_idle or local budget fields on colab rejected.
        assert!(Config::parse(&with_colab.replace("max = 8", "max = 8\nmin_idle = 1")).is_err());
        assert!(Config::parse(&with_colab.replace("max = 8", "max = 8\ncpus = 2")).is_err());
        assert!(Config::parse(&with_colab.replace("min_compute_units = 50.0", "min_compute_units = 0.0")).is_err());
        assert!(Config::parse(&with_colab.replace("max_runtimes = 3", "max_runtimes = 0")).is_err());
    }
}
