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
    /// Repository the workers register with, `owner/name`.
    pub repo: String,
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
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Timeouts {
    /// A worker whose runner is not online this long after its unit started is stopped.
    #[serde(default = "default_register")]
    pub register_s: u64,
    /// A worker running longer than this is stopped, busy or not (job time limit).
    #[serde(default = "default_max_job")]
    pub max_job_s: u64,
    /// Idle workers above the pool's `min_idle` are retired after this long without demand.
    #[serde(default = "default_scale_in")]
    pub scale_in_idle_s: u64,
}

impl Default for Timeouts {
    fn default() -> Self {
        Timeouts { register_s: default_register(), max_job_s: default_max_job(), scale_in_idle_s: default_scale_in() }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Pool {
    /// Short pool name, part of every worker name. Lower-case letter first, then up to 7 of [a-z0-9].
    pub name: String,
    pub kind: Kind,
    /// The one label the pool's workers carry. Only jobs that ask for exactly this label
    /// (and nothing else) are counted as demand.
    pub label: String,
    /// Most workers of this kind at once, counting workers this controller does not own.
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
fn default_max_job() -> u64 {
    3 * 3600
}
fn default_scale_in() -> u64 {
    300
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
        let cfg: Config = toml::from_str(text).context("parsing config")?;
        cfg.validate()?;
        Ok(cfg)
    }

    pub fn validate(&self) -> Result<()> {
        if !short_name(&self.instance, 11) {
            bail!("instance {:?}: a lower-case letter, then up to 11 of [a-z0-9]", self.instance);
        }
        let parts: Vec<&str> = self.repo.split('/').collect();
        if parts.len() != 2 || parts.iter().any(|p| p.is_empty()) {
            bail!("repo {:?} must be owner/name", self.repo);
        }
        if self.poll_interval_s < 5 {
            bail!("poll_interval_s must be at least 5 (GitHub API rate limits)");
        }
        if self.pools.is_empty() {
            bail!("at least one [[pool]] is required");
        }
        let t = self.timeouts;
        if t.register_s == 0 || t.max_job_s <= t.register_s {
            bail!("timeouts: need 0 < register_s < max_job_s");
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
            if !labels.insert(p.label.to_ascii_lowercase()) {
                bail!("pool {}: label {:?} is used by another pool", p.name, p.label);
            }
            if p.max == 0 || p.min_idle > p.max {
                bail!("pool {}: need max > 0 and min_idle <= max", p.name);
            }
            if p.cpus == 0 || p.memory_mib == 0 {
                bail!("pool {}: cpus and memory_mib must be > 0", p.name);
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

    /// Resource size of a worker of `kind` that this controller does not own: the largest
    /// pool of that kind, or the largest pool overall if none has that kind.
    pub fn foreign_size(&self, kind: Kind) -> (u32, u64) {
        let largest = |only: Option<Kind>| {
            self.pools.iter().filter(|p| only.is_none_or(|k| p.kind == k)).map(|p| (p.cpus, p.memory_mib)).max()
        };
        largest(Some(kind)).or_else(|| largest(None)).unwrap_or((0, 0))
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
[[pool]]
name = "ct"
kind = "container"
label = "runnerpool-exp"
max = 2
cpus = 3
memory_mib = 5120
"#;

    #[test]
    fn parses_example_and_defaults() {
        let c = Config::parse(OK).unwrap();
        assert_eq!(c.poll_interval_s, 15);
        assert_eq!(c.timeouts.register_s, 300);
        assert_eq!(c.pools[0].kind, Kind::Container);
        let ex = include_str!("../runnerpoold.toml.example");
        Config::parse(ex).expect("example config parses");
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
}
