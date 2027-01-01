//! Probe first, then start once (CIP-115).
//!
//! Before cix starts a program, it starts the same sandbox around a command of its own that does
//! nothing, with a control process before and after it as the real unit has. What the host
//! cannot do is dropped with a visible degradation, decided on the probe alone. Then the program
//! starts exactly once, and its result is the run's result: cix never starts a program again
//! because its unit failed, since a unit can fail after its program ran.

use std::collections::hash_map::DefaultHasher;
use std::fs;
use std::hash::{Hash, Hasher};
use std::path::PathBuf;
use std::process::{Command, Stdio};

use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};

use crate::degradation::{unknown_assignment_names, warn_degradations};
use crate::manager::{find_path_program, nonce, transient_command, with_unit_diagnostics};
use crate::unit::{UnitDefinition, UnitDegradation};

/// Changes when the rungs or the probe's shape change, so an older cached decision is not used.
const CACHE_VERSION: &str = "1";

/// One thing a host may be unable to do, dropped as a whole.
struct Rung {
    reason: &'static str,
    drops: fn(&str, &str) -> bool,
}

const USER_RUNGS: &[Rung] = &[
    Rung {
        reason: "a probe unit with it failed in a control process; this service shares the host's System V IPC",
        drops: |name, _| name == "PrivateIPC",
    },
    Rung {
        reason: "a probe unit with it failed; this service shares the host's /dev/shm",
        drops: |name, value| name == "TemporaryFileSystem" && value.starts_with("/dev/shm:"),
    },
    Rung {
        reason: "a probe unit with it failed",
        drops: |name, _| name == "PrivateDevices",
    },
    Rung {
        reason: "a probe unit with the user manager's capability controls failed",
        drops: |name, _| {
            matches!(
                name,
                "AmbientCapabilities"
                    | "CapabilityBoundingSet"
                    | "ProtectKernelModules"
                    | "ProtectKernelLogs"
            )
        },
    },
];

const SYSTEM_RUNGS: &[Rung] = &[Rung {
    reason: "a probe unit with it failed on the system manager",
    drops: |name, _| name == "PrivatePIDs",
}];

/// Properties that shape how a unit runs and restarts, not its sandbox; the probe leaves them out.
/// Outside cix's slice the probe cannot make systemd stop that slice just before the real start.
const NOT_PROBED: &[&str] = &[
    "Slice",
    "Type",
    "Restart",
    "RestartSec",
    "RestartSteps",
    "RestartMaxDelaySec",
    "StartLimitIntervalSec",
    "StartLimitBurst",
    "WatchdogSec",
    "NotifyAccess",
];

pub(crate) struct Settled {
    pub definition: UnitDefinition,
    pub degraded: bool,
}

/// The unit to start: `full` with what the host cannot do dropped, or, under `--user`, the
/// degraded unit from `degraded` when not even that probe runs.
pub(crate) fn settle(
    user: bool,
    full: UnitDefinition,
    degraded: &dyn Fn() -> Result<UnitDefinition>,
) -> Result<Settled> {
    let rungs = if user { USER_RUNGS } else { SYSTEM_RUNGS };
    let harmless = find_path_program("true", has_root_directory(&full))?;
    let harmless = harmless
        .to_str()
        .context("the probe's true is not valid UTF-8")?
        .to_owned();
    let key = cache_key(user, &probe_definition(&full, &harmless));
    let cached = key.as_ref().and_then(|key| load(user, key));
    let decision = match cached {
        Some(decision) => decision,
        None => {
            let mut probe = |definition: &UnitDefinition| {
                probe_unit(user, &probe_definition(definition, &harmless))
            };
            let degraded = user.then_some(degraded);
            let decision = decide(&full, rungs, degraded, &mut probe)?;
            if let Some(key) = &key {
                store(user, key, &decision);
            }
            decision
        }
    };
    apply(&decision, rungs, full, degraded)
}

#[derive(Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Decision {
    /// Properties the manager refused when the probe unit was created.
    rejected: Vec<String>,
    /// Indices into the rungs that are dropped.
    rungs: Vec<usize>,
    /// Why the degraded unit is used; None when it is not.
    degraded: Option<String>,
}

#[derive(Debug)]
enum Outcome {
    Ran,
    Rejected(Vec<String>),
    Failed(String),
}

fn decide(
    full: &UnitDefinition,
    rungs: &[Rung],
    degraded: Option<&dyn Fn() -> Result<UnitDefinition>>,
    probe: &mut dyn FnMut(&UnitDefinition) -> Result<Outcome>,
) -> Result<Decision> {
    let mut rejected = Vec::new();
    let Err(mut failure) = attempt(full, &mut rejected, probe)? else {
        return Ok(Decision {
            rejected,
            ..Decision::default()
        });
    };
    let applicable = (0..rungs.len())
        .filter(|&index| {
            full.properties
                .iter()
                .any(|(name, value)| (rungs[index].drops)(name, value))
        })
        .collect::<Vec<_>>();
    let mut chosen = Vec::new();
    for index in applicable {
        chosen.push(index);
        match attempt(&without_rungs(full, rungs, &chosen), &mut rejected, probe)? {
            Ok(()) => {
                // The rung added last was needed; the ones before it may not be on their own.
                for earlier in chosen.clone().into_iter().take(chosen.len() - 1) {
                    let trial = chosen
                        .iter()
                        .copied()
                        .filter(|&index| index != earlier)
                        .collect::<Vec<_>>();
                    if attempt(&without_rungs(full, rungs, &trial), &mut rejected, probe)?.is_ok() {
                        chosen = trial;
                    }
                }
                return Ok(Decision {
                    rejected,
                    rungs: chosen,
                    degraded: None,
                });
            }
            Err(next) => failure = next,
        }
    }
    if let Some(degraded) = degraded {
        match attempt(&degraded()?, &mut rejected, probe)? {
            Ok(()) => {
                return Ok(Decision {
                    rejected,
                    rungs: Vec::new(),
                    degraded: Some(failure),
                })
            }
            Err(next) => failure = next,
        }
    }
    bail!("a probe unit with this sandbox failed, so cix did not start the program: {failure}")
}

/// Probes `definition` without the properties refused so far; a refusal is added and probed
/// again. Ok(Err) carries why the probe failed.
fn attempt(
    definition: &UnitDefinition,
    rejected: &mut Vec<String>,
    probe: &mut dyn FnMut(&UnitDefinition) -> Result<Outcome>,
) -> Result<std::result::Result<(), String>> {
    loop {
        let trial = retain(definition, |name, _| !rejected.iter().any(|r| r == name));
        match probe(&trial)? {
            Outcome::Ran => return Ok(Ok(())),
            Outcome::Failed(why) => return Ok(Err(why)),
            Outcome::Rejected(names) => {
                let new = names
                    .into_iter()
                    .filter(|name| !rejected.contains(name))
                    .collect::<Vec<_>>();
                if new.is_empty() {
                    return Ok(Err("the manager refused the probe unit".into()));
                }
                rejected.extend(new);
            }
        }
    }
}

fn apply(
    decision: &Decision,
    rungs: &[Rung],
    full: UnitDefinition,
    degraded: &dyn Fn() -> Result<UnitDefinition>,
) -> Result<Settled> {
    let base = match &decision.degraded {
        Some(why) => {
            eprintln!("warning: the user manager rejected mount-namespace sandboxing ({why})");
            eprintln!(
                "warning: running without PrivateUsers, PrivatePIDs, ProtectSystem, ProtectHome, PrivateTmp, and BindPaths; this is the D13 degraded development path"
            );
            let degraded = degraded()?;
            warn_degradations(&degraded.degradations);
            degraded
        }
        None => full,
    };
    let reason = |name: &str, value: &str| {
        if decision.rejected.iter().any(|rejected| rejected == name) {
            return Some("the manager refused it when cix created a probe unit");
        }
        decision
            .rungs
            .iter()
            .map(|&index| &rungs[index])
            .find(|rung| (rung.drops)(name, value))
            .map(|rung| rung.reason)
    };
    let degradations = base
        .properties
        .iter()
        .filter_map(|(name, value)| {
            reason(name, value).map(|reason| UnitDegradation {
                property: format!("{name}={value}"),
                reason: reason.into(),
            })
        })
        .collect::<Vec<_>>();
    warn_degradations(&degradations);
    Ok(Settled {
        definition: retain(&base, |name, value| reason(name, value).is_none()),
        degraded: decision.degraded.is_some() || !degradations.is_empty(),
    })
}

fn without_rungs(definition: &UnitDefinition, rungs: &[Rung], chosen: &[usize]) -> UnitDefinition {
    retain(definition, |name, value| {
        !chosen
            .iter()
            .any(|&index| (rungs[index].drops)(name, value))
    })
}

/// Keeps the properties, and the unit text's lines, for which `keep` holds.
fn retain(definition: &UnitDefinition, keep: impl Fn(&str, &str) -> bool) -> UnitDefinition {
    let mut definition = definition.clone();
    definition
        .properties
        .retain(|(name, value)| keep(name, value));
    let mut text = definition
        .text
        .lines()
        .filter(|line| {
            line.split_once('=')
                .is_none_or(|(name, value)| keep(name, value))
        })
        .collect::<Vec<_>>()
        .join("\n");
    text.push('\n');
    definition.text = text;
    definition
}

fn has_root_directory(definition: &UnitDefinition) -> bool {
    definition
        .properties
        .iter()
        .any(|(name, _)| name == "RootDirectory")
}

/// The unit's sandbox around `harmless`: every command becomes `harmless` with its prefix kept,
/// and a plain control process after the start and a `+` one after the stop stand in for the
/// readiness probes and the GC-root cleanup, since some hosts fail only those.
fn probe_definition(definition: &UnitDefinition, harmless: &str) -> UnitDefinition {
    let mut properties = definition
        .properties
        .iter()
        .filter(|(name, _)| !NOT_PROBED.contains(&name.as_str()))
        .map(|(name, value)| {
            if name.starts_with("Exec") {
                let prefix = value
                    .chars()
                    .take_while(|character| "@-:+!|".contains(*character))
                    .collect::<String>();
                (name.clone(), format!("{prefix}{harmless}"))
            } else {
                (name.clone(), value.clone())
            }
        })
        .collect::<Vec<_>>();
    properties.push(("ExecStartPost".into(), harmless.into()));
    properties.push(("ExecStopPost".into(), format!("+{harmless}")));
    UnitDefinition {
        properties,
        argv: vec![harmless.into()],
        environment: Vec::new(),
        ..definition.clone()
    }
}

fn probe_unit(user: bool, definition: &UnitDefinition) -> Result<Outcome> {
    let name = format!("cix-probe-{}.service", nonce());
    let mut command = transient_command(&name, user, definition)?;
    command
        .args(["--quiet", "--collect", "--wait", "--service-type=oneshot"])
        .arg("--")
        .args(&definition.argv)
        .stdin(Stdio::null());
    let output = command
        .output()
        .with_context(|| format!("failed to invoke systemd-run for the probe unit {name}"))?;
    if output.status.success() {
        return Ok(Outcome::Ran);
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    let rejected = unknown_assignment_names(&stderr);
    if !rejected.is_empty() {
        return Ok(Outcome::Rejected(rejected));
    }
    let error = with_unit_diagnostics(anyhow!("{}", stderr.trim()), &name, user);
    Ok(Outcome::Failed(format!("{error:#}")))
}

/// Per boot, systemd version and probe unit; None when either cannot be read, so nothing is
/// cached.
fn cache_key(user: bool, probe: &UnitDefinition) -> Option<String> {
    let boot = fs::read_to_string("/proc/sys/kernel/random/boot_id").ok()?;
    let version = Command::new("systemctl").arg("--version").output().ok()?;
    let mut hasher = DefaultHasher::new();
    (CACHE_VERSION, boot.trim(), user).hash(&mut hasher);
    String::from_utf8_lossy(&version.stdout)
        .lines()
        .next()
        .hash(&mut hasher);
    for (name, value) in &probe.properties {
        // It names the item, whose paths other properties carry when they matter.
        if name != "LogExtraFields" {
            (name, value).hash(&mut hasher);
        }
    }
    Some(format!("{:016x}", hasher.finish()))
}

fn cache_directory(user: bool) -> Option<PathBuf> {
    if user {
        std::env::var_os("XDG_RUNTIME_DIR").map(|runtime| PathBuf::from(runtime).join("cix/probes"))
    } else {
        Some(PathBuf::from("/run/cix/probes"))
    }
}

fn load(user: bool, key: &str) -> Option<Decision> {
    let path = cache_directory(user)?.join(format!("{key}.json"));
    serde_json::from_slice(&fs::read(path).ok()?).ok()
}

/// A cache that cannot be written only costs the next run its probes.
fn store(user: bool, key: &str, decision: &Decision) {
    let Some(directory) = cache_directory(user) else {
        return;
    };
    if fs::create_dir_all(&directory).is_err() {
        return;
    }
    if let Ok(bytes) = serde_json::to_vec(decision) {
        let _ = fs::write(directory.join(format!("{key}.json")), bytes);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unit(properties: &[(&str, &str)]) -> UnitDefinition {
        UnitDefinition {
            name: "cix-run-app.service".into(),
            target: "cix-run.target".into(),
            properties: properties
                .iter()
                .map(|(name, value)| (name.to_string(), value.to_string()))
                .collect(),
            text: properties
                .iter()
                .map(|(name, value)| format!("{name}={value}\n"))
                .collect(),
            argv: vec!["/nix/store/00000000000000000000000000000000-app/bin/app".into()],
            environment: vec![("KEY".into(), "value".into())],
            degradations: Vec::new(),
        }
    }

    const SANDBOX: &[(&str, &str)] = &[
        ("PrivateUsers", "yes"),
        ("PrivateDevices", "yes"),
        ("CapabilityBoundingSet", ""),
        ("TemporaryFileSystem", "/dev/shm:mode=1777,nosuid,nodev"),
        ("PrivateIPC", "yes"),
    ];

    /// A host that fails any probe unit with one of `failing`.
    fn host(failing: &'static [&'static str]) -> impl FnMut(&UnitDefinition) -> Result<Outcome> {
        move |definition: &UnitDefinition| {
            Ok(
                match definition
                    .properties
                    .iter()
                    .find(|(name, _)| failing.contains(&name.as_str()))
                {
                    Some((name, _)) => Outcome::Failed(format!("{name} failed")),
                    None => Outcome::Ran,
                },
            )
        }
    }

    #[test]
    fn the_probe_runs_the_sandbox_around_a_harmless_command() {
        let definition = unit(&[
            ("Type", "exec"),
            ("Slice", "cix-run.slice"),
            ("Restart", "on-failure"),
            ("PrivateUsers", "yes"),
            ("ExecStartPre", "/nix/store/x-tool/bin/prepare"),
            ("ExecStartPost", "-/nix/store/x-tool/bin/ready --port 8080"),
        ]);
        let probe = probe_definition(&definition, "/bin/true");
        assert_eq!(probe.argv, ["/bin/true"]);
        assert!(probe.environment.is_empty());
        assert_eq!(
            probe.properties,
            [
                ("PrivateUsers", "yes"),
                ("ExecStartPre", "/bin/true"),
                ("ExecStartPost", "-/bin/true"),
                ("ExecStartPost", "/bin/true"),
                ("ExecStopPost", "+/bin/true"),
            ]
            .map(|(name, value)| (name.to_owned(), value.to_owned()))
        );
    }

    #[test]
    fn a_host_that_can_do_everything_drops_nothing() {
        let decision = decide(&unit(SANDBOX), USER_RUNGS, None, &mut host(&[])).unwrap();
        assert_eq!(decision, Decision::default());
    }

    #[test]
    fn only_what_the_host_cannot_do_is_dropped() {
        let full = unit(SANDBOX);
        let decision = decide(
            &full,
            USER_RUNGS,
            None,
            &mut host(&["PrivateIPC", "TemporaryFileSystem"]),
        )
        .unwrap();
        assert_eq!(decision.rungs, [0, 1]);
        let settled = apply(&decision, USER_RUNGS, full, &|| unreachable!()).unwrap();
        let names = settled
            .definition
            .properties
            .iter()
            .map(|(name, _)| name.as_str())
            .collect::<Vec<_>>();
        assert_eq!(
            names,
            ["PrivateUsers", "PrivateDevices", "CapabilityBoundingSet"]
        );
        assert!(!settled.definition.text.contains("PrivateIPC"));
        assert!(settled.degraded);

        let decision = decide(
            &unit(SANDBOX),
            USER_RUNGS,
            None,
            &mut host(&["PrivateDevices"]),
        )
        .unwrap();
        assert_eq!(
            decision.rungs,
            [2],
            "the rungs tried before it are restored"
        );
    }

    #[test]
    fn a_refused_property_is_dropped_and_probed_again() {
        let mut probes = 0;
        let mut probe = |definition: &UnitDefinition| {
            probes += 1;
            Ok(
                if definition
                    .properties
                    .iter()
                    .any(|(name, _)| name == "PrivateIPC")
                {
                    Outcome::Rejected(vec!["PrivateIPC".into()])
                } else {
                    Outcome::Ran
                },
            )
        };
        let decision = decide(&unit(SANDBOX), USER_RUNGS, None, &mut probe).unwrap();
        assert_eq!(decision.rejected, ["PrivateIPC"]);
        assert!(decision.rungs.is_empty());
        assert_eq!(probes, 2);
    }

    #[test]
    fn the_degraded_unit_is_used_only_when_no_rung_is_enough() {
        let degraded = || Ok(unit(&[("NoNewPrivileges", "yes")]));
        let decision = decide(
            &unit(SANDBOX),
            USER_RUNGS,
            Some(&degraded),
            &mut host(&["PrivateUsers"]),
        )
        .unwrap();
        assert_eq!(decision.degraded.as_deref(), Some("PrivateUsers failed"));
        assert!(decision.rungs.is_empty());

        let error = decide(
            &unit(SANDBOX),
            SYSTEM_RUNGS,
            None,
            &mut host(&["PrivateUsers"]),
        )
        .unwrap_err();
        assert!(format!("{error:#}").contains("cix did not start the program"));
    }

    #[test]
    fn a_decision_survives_the_cache_format() {
        let decision = Decision {
            rejected: vec!["PrivatePIDs".into()],
            rungs: vec![0, 1],
            degraded: Some("why".into()),
        };
        let bytes = serde_json::to_vec(&decision).unwrap();
        assert_eq!(
            serde_json::from_slice::<Decision>(&bytes).unwrap(),
            decision
        );
    }
}
