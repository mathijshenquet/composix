//! Compose trees: strict manifests, locked resolution, deterministic generations, and activation.
//!
//! ## Module map
//!
//! - `activation`: owns unit links in `/run` and the activation transaction.
//! - `cli`: owns compose command-line parsing and dispatch.
//! - `directories`: owns declared-directory materialization and unit projection.
//! - `generation`: conducts deterministic unit ordering and rendering.
//! - `host`: owns the host lock, active generations, profiles, and GC roots.
//! - `host_tests`: owns the host tests of handover, which `scripts/host-tests.sh` runs.
//! - `instances`: owns handover instances, their records, and their hooks.
//! - `model`: owns strict persisted compose and lock shapes.
//! - `names`: refuses names and old data that two composites could share.
//! - `network`: owns pod/publication types, validation, leases, and projections.
//! - `observability`: owns logs and stats command projections.
//! - `ps`: owns compose process-status projections.
//! - `resolve`: walks compose trees and resolves item references.
//! - `runtime`: conducts the host lifecycle commands.
//! - `tests`: owns crate-root unit coverage.
//!
//! Health is intentionally compiled by `cix-run`, where the manifest-owned
//! health types live. New compose feature strata belong in their own module.

mod activation;
pub mod cli;
mod directories;
mod generation;
mod host;
#[cfg(test)]
mod host_tests;
mod instances;
mod model;
mod names;
mod network;
mod observability;
mod ps;
mod resolve;
mod runtime;

pub use generation::{
    build_generation, build_generation_with_closed_root, render_generation,
    render_generation_with_closed_root, BuiltGeneration, Manifest, ManifestDegradation,
};
pub use model::{Child, Compose, ComposeService, Group, Lock};
pub use resolve::{load_and_check, CheckResult, UpdateRequest};
pub use runtime::{activate, check, clean, diff, down, prune, rollback, up};

pub use observability::{logs, result_label, stats, LogsOptions};
pub use ps::{ps, render_ps_table, PsRow};

pub(crate) fn unit_path(path: &str) -> String {
    path.bytes().fold(String::new(), |mut escaped, byte| {
        match byte {
            b'/' => escaped.push('-'),
            b'-' => escaped.push_str("\\x2d"),
            _ => escaped.push(char::from(byte)),
        }
        escaped
    })
}

/// The name of a service in the path of a directory. systemd reads the `\x2d` of a unit name
/// as an escape in some settings that take a path, and not in others. `+` is in no service name.
pub(crate) fn directory_segment(path: &str) -> String {
    unit_path(path).replace("\\x2d", "+")
}

#[cfg(test)]
mod tests {
    use super::{directory_segment, unit_path};

    #[test]
    fn unit_paths_preserve_component_boundaries() {
        assert_eq!(unit_path("tier/api"), "tier-api");
        assert_eq!(unit_path("tier-api"), r"tier\x2dapi");
        assert_ne!(unit_path("a-b/c"), unit_path("a/b-c"));
        assert_eq!(directory_segment("tier/a_b.c"), "tier-a_b.c");
        assert_eq!(directory_segment("tier-api"), "tier+api");
        assert_ne!(directory_segment("a-b/c"), directory_segment("a/b-c"));
    }
}
