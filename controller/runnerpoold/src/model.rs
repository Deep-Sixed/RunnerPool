//! Shared types: worker kinds and names, local units, GitHub runners, secrets.

use std::fmt;

use serde::{Deserialize, Serialize};

/// Worker backend. Container workers are rootless Podman (`rp-w-*` units); microVM workers
/// are Firecracker (`rp-v-*` units); Colab workers are remote disposable JIT runners on
/// reusable Google Colab CPU runtimes (`rp-c-*` supervisor units).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Container,
    Vm,
    Colab,
}

impl Kind {
    pub fn letter(self) -> char {
        match self {
            Kind::Container => 'w',
            Kind::Vm => 'v',
            Kind::Colab => 'c',
        }
    }
    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Container => "container",
            Kind::Vm => "vm",
            Kind::Colab => "colab",
        }
    }
    pub fn is_local(self) -> bool {
        matches!(self, Kind::Container | Kind::Vm)
    }
}

/// Google Colab CPU runtime machine shape.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ColabShape {
    /// 2 vCPU, ~12.7 GiB RAM (`0.08 CCU/hr` baseline).
    #[default]
    Standard,
    /// 8 vCPU, ~51 GiB RAM (`0.26 CCU/hr`; `shape=hm`).
    #[serde(alias = "high_mem", alias = "high-ram", alias = "high_ram")]
    HighMem,
}

impl ColabShape {
    pub fn as_str(self) -> &'static str {
        match self {
            ColabShape::Standard => "standard",
            ColabShape::HighMem => "highmem",
        }
    }

    /// Default per-runtime worker packing density from Gate 1/3 qualification.
    pub fn default_workers_per_runtime(self) -> u32 {
        match self {
            ColabShape::Standard => 2,
            ColabShape::HighMem => 4,
        }
    }

    pub fn from_machine_shape(code: u32) -> ColabShape {
        if code == 1 { ColabShape::HighMem } else { ColabShape::Standard }
    }

    /// Published Google Colab hourly compute-unit consumption rate for this CPU shape.
    pub fn hourly_rate_ccu(self) -> f64 {
        match self {
            ColabShape::Standard => 0.08,
            ColabShape::HighMem => 0.26,
        }
    }

    pub fn parse_str(s: &str) -> Option<ColabShape> {
        match s.trim().to_ascii_lowercase().as_str() {
            "standard" => Some(ColabShape::Standard),
            "highmem" | "high_mem" | "high-ram" | "high_ram" => Some(ColabShape::HighMem),
            _ => None,
        }
    }

    /// Infers CPU shape from Colab's endpoint naming convention (`m-hm-*` vs `m-s-*`).
    pub fn infer_from_endpoint(endpoint: &str) -> Option<ColabShape> {
        if endpoint.starts_with("m-hm-") {
            Some(ColabShape::HighMem)
        } else if endpoint.starts_with("m-s-") {
            Some(ColabShape::Standard)
        } else {
            None
        }
    }
}

/// A RunnerPool worker name. The same string is the systemd unit (`<name>.service`), the
/// container or VM, and the GitHub runner name, which is how local and GitHub state are
/// joined. Names this controller creates carry its instance id and pool:
/// `rp-<w|v>-<instance>-<pool>-<id>`. Other `rp-w-*` / `rp-v-*` names (for example
/// `rp-w-061134-1234` from `runnerpool spawn`) are foreign: counted, never touched.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct WorkerName {
    pub kind: Kind,
    /// `Some` only for names in this controller's format.
    pub owner: Option<Owner>,
    pub full: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Owner {
    pub instance: String,
    pub pool: String,
}

fn lower_alnum(s: &str, max: usize) -> bool {
    let mut c = s.chars();
    matches!(c.next(), Some('a'..='z')) && s.len() <= max && c.all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit())
}

impl WorkerName {
    pub fn new(kind: Kind, instance: &str, pool: &str, id: &str) -> WorkerName {
        WorkerName {
            kind,
            owner: Some(Owner { instance: instance.into(), pool: pool.into() }),
            full: format!("rp-{}-{instance}-{pool}-{id}", kind.letter()),
        }
    }

    /// Parses any RunnerPool worker name; `None` for names that are not RunnerPool workers.
    pub fn parse(s: &str) -> Option<WorkerName> {
        let s = s.strip_suffix(".service").unwrap_or(s);
        let kind = match s.get(..5)? {
            "rp-w-" => Kind::Container,
            "rp-v-" => Kind::Vm,
            "rp-c-" => Kind::Colab,
            _ => return None,
        };
        let rest = &s[5..];
        let parts: Vec<&str> = rest.split('-').collect();
        let owner = match parts.as_slice() {
            [inst, pool, id]
                if lower_alnum(inst, 12)
                    && lower_alnum(pool, 8)
                    && id.len() == 8
                    && id.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit()) =>
            {
                Some(Owner { instance: (*inst).into(), pool: (*pool).into() })
            }
            _ => None,
        };
        if rest.is_empty() {
            return None;
        }
        Some(WorkerName { kind, owner, full: s.to_string() })
    }

    /// The pool this name belongs to, if this controller instance owns it.
    pub fn owned_pool(&self, instance: &str) -> Option<&str> {
        self.owner.as_ref().filter(|o| o.instance == instance).map(|o| o.pool.as_str())
    }
}

impl fmt::Display for WorkerName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.full)
    }
}

/// A random 8-character id for a new worker name.
pub fn new_id() -> String {
    use rand::Rng;
    const ALPHABET: &[u8] = b"abcdefghijklmnopqrstuvwxyz0123456789";
    let mut r = rand::rng();
    (0..8).map(|_| ALPHABET[r.random_range(0..ALPHABET.len())] as char).collect()
}

/// systemd's view of a worker unit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnitState {
    /// activating or active: the worker exists and holds capacity.
    Running,
    /// deactivating: being stopped; still holds capacity.
    Stopping,
    /// failed: gone, but systemd keeps the record until it is reset.
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unit {
    pub name: WorkerName,
    pub state: UnitState,
    /// When the unit became active, in Unix seconds; `None` if systemd did not say.
    pub since: Option<u64>,
}

/// A self-hosted runner registration as GitHub reports it.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct GhRunner {
    pub id: u64,
    pub name: String,
    /// "online" or "offline".
    pub status: String,
    pub busy: bool,
}

impl GhRunner {
    pub fn online(&self) -> bool {
        self.status == "online"
    }
}

/// A credential: never printed, never logged.
#[derive(Clone)]
pub struct Secret(String);

impl Secret {
    pub fn new(s: String) -> Secret {
        Secret(s)
    }
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret(<redacted>)")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_round_trip_and_ownership() {
        let n = WorkerName::new(Kind::Vm, "p70a", "vm", "ab12cd34");
        assert_eq!(n.full, "rp-v-p70a-vm-ab12cd34");
        let p = WorkerName::parse("rp-v-p70a-vm-ab12cd34.service").unwrap();
        assert_eq!(p, n);
        assert_eq!(p.owned_pool("p70a"), Some("vm"));
        assert_eq!(p.owned_pool("other"), None);

        let c = WorkerName::new(Kind::Colab, "p70a", "colab", "12ab34cd");
        assert_eq!(c.full, "rp-c-p70a-colab-12ab34cd");
        let cp = WorkerName::parse("rp-c-p70a-colab-12ab34cd.service").unwrap();
        assert_eq!(cp, c);
        assert_eq!(cp.kind, Kind::Colab);
        assert_eq!(cp.owned_pool("p70a"), Some("colab"));
        assert!(!Kind::Colab.is_local());
        assert!(Kind::Container.is_local());
        assert!(Kind::Vm.is_local());
    }

    #[test]
    fn foreign_and_non_worker_names() {
        // runnerpool spawn's names: RunnerPool workers, but not ours.
        let f = WorkerName::parse("rp-w-061134-1234").unwrap();
        assert_eq!(f.kind, Kind::Container);
        assert!(f.owner.is_none());
        assert!(WorkerName::parse("rp-await-rp-w-1").is_none());
        assert!(WorkerName::parse("rp-microbench-x").is_none());
        assert!(WorkerName::parse("rp-w-").is_none());
        assert!(WorkerName::parse("omnilink-runner").is_none());
    }

    #[test]
    fn ids_are_valid_name_parts() {
        for _ in 0..100 {
            let n = WorkerName::new(Kind::Container, "a", "b", &new_id());
            assert_eq!(WorkerName::parse(&n.full).unwrap().owned_pool("a"), Some("b"));
        }
    }

    #[test]
    fn secrets_do_not_print() {
        let s = Secret::new("abc".into());
        assert!(!format!("{s:?}").contains("abc"));
    }
}
