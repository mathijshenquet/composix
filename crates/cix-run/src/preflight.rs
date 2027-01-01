//! Probe first, then start once (CIP-115).
//!
//! Before cix starts a program, it starts the same sandbox around the store's `true`: the
//! isolation of the unit, without the item's directories, bind sources and log fields. What the host
//! cannot do is dropped with a visible degradation, decided on the probe alone. Then the program
//! starts exactly once, and its result is the run's result: cix never starts a program again
//! because its unit failed, since a unit can fail after its program ran.

use std::collections::hash_map::DefaultHasher;
use std::fs;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};

use crate::degradation::{unknown_assignment_names, warn_degradations};
use crate::host_command::host_command;
use crate::manager::{find_path_program, nonce, transient_command, with_unit_diagnostics};
use crate::unit::{UnitDefinition, UnitDegradation};

/// Changes when the rungs or the probe's shape change, so an older cached decision is not used.
const CACHE_VERSION: &str = "3";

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

/// Properties that shape how a unit runs, restarts and logs, not its sandbox; the probe leaves
/// them out. Outside cix's slice the probe cannot make systemd stop that slice just before the
/// real start, and without the item's log fields its lines do not show as the item's.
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
    "TimeoutStartSec",
    "TimeoutStopSec",
    "KillSignal",
    "LogExtraFields",
    "ReadWritePaths",
];

/// The item's own directories. The probe tests what the host can isolate, not the item: it must
/// not create or remove a directory a running instance uses.
fn managed_directory(name: &str) -> bool {
    ["Runtime", "State", "Cache", "Logs", "Configuration"]
        .iter()
        .any(|kind| name.starts_with(&format!("{kind}Directory")))
}

/// A bind with a store path as its source and the same target: whether the host can mount
/// there is the host's, while a missing source is the item's and must not weaken the sandbox.
/// A file source gets a file, anything else a directory; options depend on the source's file
/// system and are left out.
fn probe_bind(value: &str, harmless: &str) -> String {
    let directory = Path::new(harmless)
        .parent()
        .and_then(Path::to_str)
        .unwrap_or(harmless);
    value
        .split_whitespace()
        .map(|bind| {
            let (optional, bind) = match bind.strip_prefix('-') {
                Some(bind) => ("-", bind),
                None => ("", bind),
            };
            let (source, target) = bind.split_once(':').unwrap_or((bind, bind));
            let target = target.split(':').next().unwrap_or(target);
            if source.starts_with("/nix/store") {
                return format!("{optional}{source}:{target}");
            }
            let stand_in = if Path::new(source).is_file() {
                harmless
            } else {
                directory
            };
            format!("{optional}{stand_in}:{target}")
        })
        .collect::<Vec<_>>()
        .join(" ")
}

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
    let harmless = harmless_program(has_root_directory(&full))?;
    let key = cache_key(user, &probe_definition(&full, &harmless, user)?);
    let cached = key.as_ref().and_then(|key| load(user, key));
    let decision = match cached {
        Some(decision) => decision,
        None => {
            let mut probe = |definition: &UnitDefinition| {
                probe_unit(user, &probe_definition(definition, &harmless, user)?)
            };
            let degraded = user.then_some(degraded);
            let decision = decide(&full, rungs, degraded, &mut probe)?;
            // The degraded unit gives up the whole sandbox; a later run probes again.
            if let (Some(key), false) = (&key, decision.degraded) {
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
    /// Whether the degraded unit is used.
    degraded: bool,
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
                return recheck(full, rejected, chosen, false, probe);
            }
            Err(next) => failure = next,
        }
    }
    if let Some(degraded) = degraded {
        let degraded = degraded().map_err(|error| {
            anyhow!(
                "a probe unit with this sandbox failed ({}) and {error:#}, so cix did not start the program",
                summary(&failure)
            )
        })?;
        match attempt(&degraded, &mut rejected, probe)? {
            Ok(()) => return recheck(full, rejected, Vec::new(), true, probe),
            Err(next) => failure = next,
        }
    }
    bail!(
        "a probe unit with this sandbox failed, so cix did not start the program: {}",
        summary(&failure)
    )
}

/// The lines of a probe's journal that say what systemd could not set up.
fn summary(failure: &str) -> String {
    let lines = failure
        .lines()
        .filter(|line| line.contains("Failed to set up") || line.contains("Failed at step"))
        .map(|line| line.split_once(": ").map_or(line, |(_, rest)| rest))
        .collect::<Vec<_>>();
    if lines.is_empty() {
        failure.to_owned()
    } else {
        lines.join("; ")
    }
}

/// A weaker decision is used only when the full unit fails once more, so one passing failure
/// cannot cost the sandbox.
fn recheck(
    full: &UnitDefinition,
    mut rejected: Vec<String>,
    rungs: Vec<usize>,
    degraded: bool,
    probe: &mut dyn FnMut(&UnitDefinition) -> Result<Outcome>,
) -> Result<Decision> {
    if attempt(full, &mut rejected, probe)?.is_ok() {
        return Ok(Decision {
            rejected,
            ..Decision::default()
        });
    }
    Ok(Decision {
        rejected,
        rungs,
        degraded,
    })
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
    let base = if decision.degraded {
        eprintln!(
            "warning: dropped the closed root, PrivateUsers, PrivatePIDs, ProtectSystem, ProtectHome, PrivateTmp and BindPaths, so the program sees the files of this host: a probe unit with them failed twice; this is the D13 degraded development path"
        );
        let degraded = degraded()?;
        warn_degradations(&degraded.degradations);
        degraded
    } else {
        full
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
        degraded: decision.degraded || !degradations.is_empty(),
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

/// The unit's sandbox around `harmless`: every command becomes `harmless` with its prefix kept.
/// A plain control process after the start stands in for readiness probes and shows what a
/// manager applies only to control processes: a user manager ignores PrivateIPC for the main
/// process and fails it in a control process. In system mode a `+` one after the stop stands in
/// for the GC-root cleanup, added after the probe; under `--user` the real unit has none.
fn probe_definition(
    definition: &UnitDefinition,
    harmless: &str,
    user: bool,
) -> Result<UnitDefinition> {
    let as_root = host_command(harmless)?;
    let mut properties = definition
        .properties
        .iter()
        .filter(|(name, _)| !NOT_PROBED.contains(&name.as_str()) && !managed_directory(name))
        .map(|(name, value)| {
            if matches!(name.as_str(), "BindPaths" | "BindReadOnlyPaths") {
                (name.clone(), probe_bind(value, harmless))
            } else if name.starts_with("Exec") {
                let prefix = value
                    .chars()
                    .take_while(|character| "@-:+!|".contains(*character))
                    .collect::<String>();
                match prefix.split_once('+') {
                    Some((before, _)) => (name.clone(), format!("{before}{as_root}")),
                    None => (name.clone(), format!("{prefix}{harmless}")),
                }
            } else {
                (name.clone(), value.clone())
            }
        })
        .collect::<Vec<_>>();
    properties.push(("ExecStartPost".into(), harmless.into()));
    if !user {
        properties.push(("ExecStopPost".into(), as_root));
    }
    Ok(UnitDefinition {
        properties,
        argv: vec![harmless.into()],
        environment: Vec::new(),
        ..definition.clone()
    })
}

/// A `true` the sandbox cannot hide: from the store, or, without a closed root, the system's.
fn harmless_program(closed_root: bool) -> Result<String> {
    let program = match find_path_program("true", true) {
        Ok(program) => program,
        Err(error) if closed_root => return Err(error),
        Err(error) => ["/usr/bin/true", "/bin/true"]
            .into_iter()
            .map(PathBuf::from)
            .find(|path| path.is_file())
            .ok_or(error)?,
    };
    program
        .to_str()
        .map(str::to_owned)
        .context("the probe's true is not valid UTF-8")
}

/// Whether the probe unit ran and how it ended, from systemd's own state: a unit that failed
/// stays loaded as failed (no `--collect`). Anything else means it did not run to completion, and
/// cix cannot tell what the host can do.
fn probe_unit(user: bool, definition: &UnitDefinition) -> Result<Outcome> {
    let name = format!("cix-probe-{}.service", nonce());
    let mut command = transient_command(&name, user, definition)?;
    command
        .args(["--quiet", "--wait", "--service-type=oneshot"])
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
    let state = systemctl(user, &["show", "--property=ActiveState", "--value", &name]);
    if state.as_deref().map(str::trim) == Some("failed") {
        let error = with_unit_diagnostics(anyhow!("{}", stderr.trim()), &name, user);
        let _ = systemctl(user, &["reset-failed", &name]);
        return Ok(Outcome::Failed(format!("{error:#}")));
    }
    let _ = systemctl(user, &["stop", &name]);
    bail!(
        "the probe unit {name} did not run to completion, so cix cannot tell what this host can isolate and did not start the program; run it again ({})",
        stderr.trim()
    )
}

fn systemctl(user: bool, args: &[&str]) -> Option<String> {
    let mut command = Command::new("systemctl");
    if user {
        command.arg("--user");
    }
    let output = command.args(args).output().ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).into_owned())
}

/// Per boot, systemd version and probe unit; None when either cannot be read, so nothing is
/// cached. The root and the dynamic user carry the name of the run, and say nothing about the
/// host.
fn cache_key(user: bool, probe: &UnitDefinition) -> Option<String> {
    let boot = fs::read_to_string("/proc/sys/kernel/random/boot_id").ok()?;
    let version = Command::new("systemctl").arg("--version").output().ok()?;
    let mut hasher = DefaultHasher::new();
    (CACHE_VERSION, boot.trim(), user).hash(&mut hasher);
    String::from_utf8_lossy(&version.stdout)
        .lines()
        .next()
        .hash(&mut hasher);
    let dynamic = probe
        .properties
        .iter()
        .any(|(name, value)| name == "DynamicUser" && value == "yes");
    for (name, value) in &probe.properties {
        let of_this_run = name == "RootDirectory" || (dynamic && name == "User");
        (name, (!of_this_run).then_some(value)).hash(&mut hasher);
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
    fn the_probe_tests_the_sandbox_not_the_item() {
        let resolver = tempfile::NamedTempFile::new().unwrap();
        let resolver = format!("{}:/etc/resolv.conf", resolver.path().display());
        let definition = unit(&[
            ("Type", "exec"),
            ("Slice", "cix-run.slice"),
            ("Restart", "on-failure"),
            ("LogExtraFields", "CIX_ITEM=/nix/store/x-item"),
            ("PrivateUsers", "yes"),
            ("StateDirectory", "cix-run-app"),
            ("RuntimeDirectoryMode", "0700"),
            ("BindPaths", "%S/cix-run-app:/var/lib/app"),
            (
                "BindPaths",
                "-/srv/operator:/data:idmap /nix/store/x-data:/data2",
            ),
            ("BindReadOnlyPaths", &resolver),
            ("ExecStartPre", "/nix/store/x-tool/bin/prepare"),
            ("ExecStartPost", "-/nix/store/x-tool/bin/ready --port 8080"),
        ]);
        let expected = |rest: &[(&str, &str)]| {
            [
                ("PrivateUsers", "yes"),
                ("BindPaths", "/bin:/var/lib/app"),
                ("BindPaths", "-/bin:/data /nix/store/x-data:/data2"),
                ("BindReadOnlyPaths", "/bin/true:/etc/resolv.conf"),
                ("ExecStartPre", "/bin/true"),
                ("ExecStartPost", "-/bin/true"),
                ("ExecStartPost", "/bin/true"),
            ]
            .iter()
            .chain(rest)
            .map(|(name, value)| (name.to_string(), value.to_string()))
            .collect::<Vec<_>>()
        };
        let user = probe_definition(&definition, "/bin/true", true).unwrap();
        assert_eq!(user.argv, ["/bin/true"]);
        assert!(user.environment.is_empty());
        assert_eq!(user.properties, expected(&[]));
        let system = probe_definition(&definition, "/bin/true", false).unwrap();
        assert_eq!(
            system.properties,
            expected(&[("ExecStopPost", "+/bin/true")])
        );

        let closed = unit(&[("BindReadOnlyPaths", "/nix/store")]);
        let closed = probe_definition(&closed, "/bin/true", true).unwrap();
        assert!(closed
            .properties
            .contains(&("BindReadOnlyPaths".into(), "/nix/store:/nix/store".into())));
    }

    #[test]
    fn a_host_that_can_do_everything_drops_nothing() {
        let decision = decide(&unit(SANDBOX), USER_RUNGS, None, &mut host(&[])).unwrap();
        assert_eq!(decision, Decision::default());
    }

    #[test]
    fn only_what_the_host_cannot_do_is_dropped() {
        let full = unit(SANDBOX);
        let decision = decide(&full, USER_RUNGS, None, &mut host(&["PrivateIPC"])).unwrap();
        assert_eq!(decision.rungs, [0]);
        let settled = apply(&decision, USER_RUNGS, full, &|| unreachable!()).unwrap();
        let names = settled
            .definition
            .properties
            .iter()
            .map(|(name, _)| name.as_str())
            .collect::<Vec<_>>();
        assert_eq!(
            names,
            [
                "PrivateUsers",
                "PrivateDevices",
                "CapabilityBoundingSet",
                "TemporaryFileSystem"
            ]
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
            [1],
            "the rungs tried before it are restored"
        );
    }

    #[test]
    fn a_probe_that_fails_once_weakens_nothing() {
        let mut probes = 0;
        let mut probe = |_: &UnitDefinition| {
            probes += 1;
            Ok(if probes == 1 {
                Outcome::Failed("passing failure".into())
            } else {
                Outcome::Ran
            })
        };
        let decision = decide(&unit(SANDBOX), USER_RUNGS, None, &mut probe).unwrap();
        assert_eq!(decision, Decision::default());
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
        assert!(decision.degraded);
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
            degraded: true,
        };
        let bytes = serde_json::to_vec(&decision).unwrap();
        assert_eq!(
            serde_json::from_slice::<Decision>(&bytes).unwrap(),
            decision
        );
    }
}
