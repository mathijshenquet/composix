//! Services with `handover` run as two instances, `blue` and `green`, of which one is the
//! target (CIP-116). This module renders their units and keeps their record; the hooks in
//! those units and `cix up` are the only writers of it.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};

use crate::{
    directory_segment,
    generation::{Manifest, UnitKind},
    host::{self, Lock},
    unit_path,
};

pub(crate) const INSTANCES: [&str; 2] = ["blue", "green"];

/// Where the condition hook writes `CIX_ROLE` for the start it allowed. systemd reads the
/// name of an `EnvironmentFile=` as a glob, so it holds no backslash.
pub(crate) fn env_file(composite: &str, service: &str, instance: &str) -> PathBuf {
    directory(composite).join(format!("{}@{instance}.env", directory_segment(service)))
}

/// Creates the empty env file that the instance `unit` needs to start at all, where it is
/// missing: after a boot `/run` is empty. Empty means no role, and the condition hook
/// exits with 0 only after it wrote one.
pub(crate) fn create_env_file(unit: &Path) -> Result<()> {
    let text = fs::read_to_string(unit).with_context(|| format!("reading {}", unit.display()))?;
    let file = text
        .lines()
        .find_map(|line| line.strip_prefix("EnvironmentFile="))
        .map(PathBuf::from)
        .with_context(|| format!("{} names no env file", unit.display()))?;
    if let Some(parent) = file.parent() {
        fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
    }
    match fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&file)
    {
        Ok(_) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        Err(error) => Err(error).with_context(|| format!("creating {}", file.display())),
    }
}

/// The directory in `/run` with what the hooks know about the instances of `composite`.
pub(crate) fn directory(composite: &str) -> PathBuf {
    Path::new("/run/cix-compose")
        .join(composite)
        .join("instances")
}

/// The `+` value that runs the hook `event` of `instance` as root, through the launcher of
/// `cix_run::host_command`: without the environment of the unit, on the host's mounts.
fn hook_line(composite: &str, service: &str, instance: &str, event: &[&str]) -> Result<String> {
    let binary =
        std::env::current_exe().context("finding the cix binary for the instance hooks")?;
    let words = [binary.display().to_string(), "instance-hook".into()]
        .into_iter()
        .chain([composite, service, instance].map(str::to_owned))
        .chain(event.iter().map(|word| (*word).to_owned()))
        .collect::<Vec<_>>();
    // Checked names and paths: a word that systemd would split or expand is a bug.
    if let Some(word) = words.iter().find(|word| {
        word.is_empty()
            || !word
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "/._+-@".contains(c))
    }) {
        bail!("{word:?} cannot be a word of an instance hook");
    }
    cix_run::host_command::host_command(&words.join(" "))
}

/// What makes a unit an instance, beside `render`: each value goes through the compiler of
/// the unit, as the properties of a service do.
pub(crate) fn unit_properties(
    composite: &str,
    service: &str,
    instance: &str,
) -> Result<Vec<(String, String)>> {
    let hook = |event: &str| hook_line(composite, service, instance, &[event]);
    Ok(vec![
        ("Environment".into(), format!("CIX_INSTANCE={instance}")),
        // Without `-`: a missing file fails the start. cix creates it empty when it links
        // the instance, and only a condition that wrote CIX_ROLE to it exits with 0.
        (
            "EnvironmentFile".into(),
            env_file(composite, service, instance).display().to_string(),
        ),
        ("ExecCondition".into(), hook("condition")?),
        // With `-`: a READY or stop hook that fails leaves the program alone.
        ("ExecStartPost".into(), format!("-{}", hook("ready")?)),
        ("ExecStopPost".into(), format!("-{}", hook("stopped")?)),
    ])
}

/// `cix-<composite>-<service>@<instance>.service`, from the unit name the service would have
/// without `handover`.
pub(crate) fn unit_name(service_unit: &str, instance: &str) -> String {
    let base = service_unit
        .strip_suffix(".service")
        .expect("a service unit name");
    format!("{base}@{instance}.service")
}

/// The unit text of `instance`, from the text the service would have without `handover`.
///
/// Both instances share what belongs to the service: identity, secrets, durable
/// directories. systemd names a dynamic user after the unit name up to the `@`, so both
/// get the user the service has without handover. Each has its own runtime directory, restarts always (the hooks decide
/// whether it may start at all), and has no start timeout, since one could hit the moment
/// at which it takes the lease. `text` is compiled with `properties`.
pub(crate) fn render(text: &str, runtime_base: &str, instance: &str) -> String {
    let own_base = format!("{runtime_base}@{instance}");
    let mut output = String::new();
    let mut section = "";
    for line in text.lines() {
        if line.starts_with('[') {
            if section == "[Service]" {
                output.push_str(INSTANCE_SERVICE);
            }
            section = line;
        }
        let (key, value) = line.split_once('=').unwrap_or((line, ""));
        let line = match (section, key) {
            ("[Unit]", "Description") => format!("{line} ({instance})"),
            ("[Unit]", "StartLimitIntervalSec" | "StartLimitBurst") => continue,
            ("[Service]", "Restart" | "TimeoutStartSec") => continue,
            ("[Service]", "RuntimeDirectory") => format!(
                "RuntimeDirectory={}",
                value
                    .split(' ')
                    .map(|path| rebase(path, runtime_base, &own_base))
                    .collect::<Vec<_>>()
                    .join(" ")
            ),
            ("[Service]", "BindPaths") => format!(
                "BindPaths={}",
                value
                    .strip_prefix("/run/")
                    .map(|rest| format!("/run/{}", rebase(rest, runtime_base, &own_base)))
                    .unwrap_or_else(|| value.to_owned())
            ),
            _ => line.to_owned(),
        };
        output.push_str(&line);
        output.push('\n');
        if line == "[Unit]" {
            output.push_str("StartLimitIntervalSec=0\n");
        }
    }
    if section == "[Service]" {
        output.push_str(INSTANCE_SERVICE);
    }
    output
}

const INSTANCE_SERVICE: &str = "Restart=always\nTimeoutStartSec=infinity\n";

fn rebase(path: &str, base: &str, own_base: &str) -> String {
    match path.strip_prefix(base) {
        Some(rest) if rest.is_empty() || rest.starts_with('/') => format!("{own_base}{rest}"),
        _ => path.to_owned(),
    }
}

/// One place of a service: the target, at most one candidate, and the generation each
/// instance was started from. cix keeps it, and nobody else writes it.
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct Place {
    pub(crate) target: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) candidate: Option<String>,
    pub(crate) generation: BTreeMap<String, PathBuf>,
}

impl Place {
    pub(crate) fn other(instance: &str) -> &'static str {
        if instance == "blue" {
            "green"
        } else {
            "blue"
        }
    }
}

/// The only place the first version has (CIP-116 §3.2).
const MAIN: &str = "main";

/// What the hooks know of one instance's current run: it passed its condition, and
/// whether it said `READY` since.
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct Run {
    pub(crate) invocation: String,
    pub(crate) ready: bool,
    /// `retire` sent its stop signal to this run.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) signalled: bool,
}

/// The services of `manifest` that have `handover`, with their two instance units.
pub(crate) fn services(manifest: &Manifest) -> BTreeMap<String, BTreeMap<String, String>> {
    let mut services: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
    for (unit, entry) in &manifest.units {
        if entry.kind == UnitKind::Instance {
            let service = entry
                .service
                .clone()
                .expect("an instance names its service");
            let instance = unit
                .rsplit_once('@')
                .and_then(|(_, rest)| rest.strip_suffix(".service"))
                .expect("an instance unit name");
            services
                .entry(service)
                .or_default()
                .insert(instance.to_owned(), unit.clone());
        }
    }
    services
}

fn record_directory(composite: &str) -> PathBuf {
    host::composite_directory(composite).join("instances")
}

fn record_path(composite: &str, service: &str) -> PathBuf {
    record_directory(composite).join(record_file(service))
}

/// The file name of the record of `service`: its path escaped as in its unit name.
fn record_file(service: &str) -> String {
    format!("{}.json", unit_path(service))
}

/// The service whose record `file` is: what `record_file` escaped, undone.
fn record_service(file: &str) -> Option<String> {
    Some(
        file.strip_suffix(".json")?
            .replace('-', "/")
            .replace("\\x2d", "-"),
    )
}

/// The recorded services that `services` no longer has.
fn forgotten<'a>(
    recorded: impl IntoIterator<Item = &'a String>,
    services: &BTreeMap<String, BTreeMap<String, String>>,
) -> Vec<&'a String> {
    recorded
        .into_iter()
        .filter(|service| !services.contains_key(*service))
        .collect()
}

/// The lock of a service's record and runs. Never held while waiting for a job.
pub(crate) fn lock(composite: &str, service: &str) -> Result<Lock> {
    Lock::service(
        &directory(composite),
        &format!("{}.lock", unit_path(service)),
    )
}

pub(crate) fn read_record(composite: &str, service: &str) -> Result<Option<Place>> {
    let path = record_path(composite, service);
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).with_context(|| format!("reading {}", path.display())),
    };
    // cix writes the file, so only a hand or a broken disk makes it unreadable.
    let what_to_do = || {
        format!(
            "restore it, or move it aside to start {service} afresh as blue: mv {} {}.broken",
            path.display(),
            path.display()
        )
    };
    let mut places: BTreeMap<String, Place> =
        serde_json::from_slice(&bytes).with_context(|| {
            format!(
                "{} is not a record of instances; {}",
                path.display(),
                what_to_do()
            )
        })?;
    let place = places
        .remove(MAIN)
        .with_context(|| format!("{} has no place {MAIN:?}; {}", path.display(), what_to_do()))?;
    if !INSTANCES.contains(&place.target.as_str())
        || place
            .candidate
            .as_deref()
            .is_some_and(|candidate| candidate == place.target || !INSTANCES.contains(&candidate))
        || !place.generation.contains_key(&place.target)
    {
        bail!(
            "{} names instances that cannot be; {}",
            path.display(),
            what_to_do()
        );
    }
    Ok(Some(place))
}

/// Replaces the record whole and flushes it before it returns.
pub(crate) fn write_record(composite: &str, service: &str, place: &Place) -> Result<()> {
    let record = BTreeMap::from([(MAIN, place)]);
    host::write_durably(
        &record_path(composite, service),
        &serde_json::to_vec_pretty(&record)?,
    )
}

/// Every record of `composite`, by service.
pub(crate) fn records(composite: &str) -> Result<BTreeMap<String, Place>> {
    let (records, mut unreadable) = readable_records(composite)?;
    match unreadable.pop_first() {
        Some((_, error)) => Err(error),
        None => Ok(records),
    }
}

/// The records of `composite` that can be read, and the error of each other one.
fn readable_records(
    composite: &str,
) -> Result<(BTreeMap<String, Place>, BTreeMap<String, anyhow::Error>)> {
    let directory = record_directory(composite);
    let entries = match fs::read_dir(&directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Default::default()),
        Err(error) => {
            return Err(error).with_context(|| format!("reading {}", directory.display()))
        }
    };
    let mut records = BTreeMap::new();
    let mut unreadable = BTreeMap::new();
    for entry in entries {
        let path = entry?.path();
        let Some(service) = path
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(record_service)
        else {
            continue;
        };
        match read_record(composite, &service) {
            Ok(place) => {
                records.insert(service, place.context("a record that was just listed")?);
            }
            Err(error) => {
                unreadable.insert(service, error);
            }
        }
    }
    Ok((records, unreadable))
}

pub(crate) fn forget(composite: &str) -> Result<()> {
    for directory in [record_directory(composite), directory(composite)] {
        match fs::remove_dir_all(&directory) {
            Ok(()) => {}
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => {
                return Err(error).with_context(|| format!("removing {}", directory.display()))
            }
        }
    }
    Ok(())
}

fn runs_path(composite: &str, service: &str) -> PathBuf {
    directory(composite).join(format!("{}.runs", unit_path(service)))
}

/// The instances that passed their condition and still run in that invocation. A stop
/// hook that failed leaves its run in the file, so what the file says is checked against
/// systemd.
pub(crate) fn runs(composite: &str, service: &str) -> Result<BTreeMap<String, Run>> {
    let unit = crate::activation::service_unit_name(composite, service);
    let mut live = BTreeMap::new();
    for (instance, run) in recorded_runs(composite, service)? {
        // systemctl prints properties in its own order, not in the order asked for.
        let output = host::command(
            "systemctl",
            &[
                "show",
                "-p",
                "InvocationID",
                "-p",
                "ActiveState",
                &unit_name(&unit, &instance),
            ],
        )?;
        let output = String::from_utf8_lossy(&output.stdout);
        let property = |name: &str| {
            output
                .lines()
                .find_map(|line| line.strip_prefix(name)?.strip_prefix('='))
                .unwrap_or("")
        };
        let (invocation, state) = (property("InvocationID"), property("ActiveState"));
        if invocation == run.invocation && !matches!(state, "inactive" | "failed" | "") {
            live.insert(instance, run);
        }
    }
    Ok(live)
}

/// The runs as the hooks wrote them, some perhaps ended without a hook.
fn recorded_runs(composite: &str, service: &str) -> Result<BTreeMap<String, Run>> {
    let path = runs_path(composite, service);
    match fs::read(&path) {
        // A half-written file cannot be: it is replaced whole.
        Ok(bytes) => {
            serde_json::from_slice(&bytes).with_context(|| format!("reading {}", path.display()))
        }
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(BTreeMap::new()),
        Err(error) => Err(error).with_context(|| format!("reading {}", path.display())),
    }
}

fn write_runs(composite: &str, service: &str, runs: &BTreeMap<String, Run>) -> Result<()> {
    replace(&runs_path(composite, service), &serde_json::to_vec(runs)?)
}

/// Replaces a file in `/run` whole; it does not outlive a reboot, so no flush.
fn replace(path: &Path, contents: &[u8]) -> Result<()> {
    let parent = path.parent().context("a file in a directory")?;
    fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
    let temporary = parent.join(format!(
        ".{}.new",
        path.file_name()
            .and_then(|name| name.to_str())
            .context("a file name")?
    ));
    fs::write(&temporary, contents).with_context(|| format!("writing {}", temporary.display()))?;
    fs::rename(&temporary, path).with_context(|| format!("saving {}", path.display()))
}

/// `cix instance-hook`. A hook never takes a healthy service down: the condition exits
/// with 1 only for "not wanted" and with 255 on an error, so that systemd tries the start
/// again; the others may fail without touching the program.
pub(crate) fn hook(
    composite: &str,
    service: &str,
    instance: &str,
    event: &str,
    invocation: Option<&str>,
) -> Result<()> {
    if !INSTANCES.contains(&instance) {
        bail!("{instance:?} is not an instance");
    }
    // The launcher of the `+` lines has moved it to the host's mounts already.
    match event {
        "condition" => match condition(composite, service, instance) {
            Ok(Condition::Start) => Ok(()),
            Ok(Condition::NotWanted) => std::process::exit(1),
            Err(error) => {
                eprintln!("error: {error:#}");
                std::process::exit(255)
            }
        },
        "ready" => ready(composite, service, instance),
        "stopped" => stopped(composite, service, instance),
        "retire" => {
            let invocation = invocation.context("retire names the run it retires")?;
            retire(composite, service, instance, invocation)
        }
        _ => bail!("{event:?} is not an instance hook"),
    }
}

/// What the condition hook answers systemd.
pub(crate) enum Condition {
    Start,
    NotWanted,
}

/// `ExecCondition=`: only the target and the candidate may start, and the candidate only
/// while a change waits for it: after a reboot, or a start of the composite's target, a
/// record can still name one. It writes the role it decided on for the process, and
/// records the run.
pub(crate) fn condition(composite: &str, service: &str, instance: &str) -> Result<Condition> {
    let _lock = lock(composite, service)?;
    let mut place = read_record(composite, service)?
        .with_context(|| format!("no record of the instances of {service}"))?;
    let role = if place.target == instance {
        "target"
    } else if place.candidate.as_deref() == Some(instance) {
        if crate::activation::pending(&crate::activation::Layout::system(), composite)?.is_none() {
            return Ok(Condition::NotWanted);
        }
        if recorded_runs(composite, service)?.contains_key(instance) {
            // An earlier run of this candidate ended without its stopped hook, in a crash:
            // it exited before READY, so it is no candidate any more.
            place.candidate = None;
            write_record(composite, service, &place)?;
            let mut runs = recorded_runs(composite, service)?;
            runs.remove(instance);
            write_runs(composite, service, &runs)?;
            return Ok(Condition::NotWanted);
        }
        "candidate"
    } else {
        return Ok(Condition::NotWanted);
    };
    replace(
        &env_file(composite, service, instance),
        format!("CIX_ROLE={role}\n").as_bytes(),
    )?;
    let unit = unit_name(
        &crate::activation::service_unit_name(composite, service),
        instance,
    );
    let mut runs = runs(composite, service)?;
    runs.insert(
        instance.to_owned(),
        Run {
            invocation: properties(&unit, &["InvocationID"])?
                .remove("InvocationID")
                .unwrap_or_default(),
            ..Run::default()
        },
    );
    write_runs(composite, service, &runs)?;
    Ok(Condition::Start)
}

/// `ExecStartPost=`: the candidate that says `READY` becomes the target, and the deploy
/// completes when every service has handed over.
pub(crate) fn ready(composite: &str, service: &str, instance: &str) -> Result<()> {
    {
        let _lock = lock(composite, service)?;
        let mut runs = runs(composite, service)?;
        runs.entry(instance.to_owned()).or_default().ready = true;
        write_runs(composite, service, &runs)?;
        take_over(composite, service, instance, &runs)?;
    }
    crate::activation::complete_after_release(composite);
    Ok(())
}

/// Under the service's lock: the candidate `instance`, which said `READY`, becomes the
/// target, and `retire` is armed for the other.
fn take_over(
    composite: &str,
    service: &str,
    instance: &str,
    runs: &BTreeMap<String, Run>,
) -> Result<()> {
    let mut place = read_record(composite, service)?
        .with_context(|| format!("no record of the instances of {service}"))?;
    if place.candidate.as_deref() == Some(instance) {
        place.target = instance.to_owned();
        place.candidate = None;
        write_record(composite, service, &place)?;
        let other = Place::other(instance);
        if let Some(run) = runs.get(other) {
            if let Err(error) =
                arm_retire(composite, service, &place.generation[instance], other, run)
            {
                eprintln!("warning: {other} of {service} will not be retired: {error:#}");
            }
        }
    }
    Ok(())
}

/// Finishes a `READY` that its hook recorded in the runs file but not in the record, as
/// on a full disk: the candidate said it, so it takes over now.
pub(crate) fn ready_again(composite: &str, service: &str) -> Result<()> {
    let _lock = lock(composite, service)?;
    let Some(candidate) = read_record(composite, service)?.and_then(|place| place.candidate) else {
        return Ok(());
    };
    let runs = runs(composite, service)?;
    if runs.get(&candidate).is_some_and(|run| run.ready) {
        take_over(composite, service, &candidate, &runs)?;
    }
    Ok(())
}

/// With `handover.retire`, a transient timer sends the old instance its stop signal that
/// long after this `READY`. It names the run it retires, so that it touches no later one.
fn arm_retire(
    composite: &str,
    service: &str,
    generation: &Path,
    instance: &str,
    run: &Run,
) -> Result<()> {
    let manifest = crate::activation::load_manifest(generation)?;
    let Some(retire) = manifest
        .services
        .get(service)
        .and_then(|service| service.handover.as_ref())
        .and_then(|handover| handover.retire.clone())
    else {
        return Ok(());
    };
    let unit = unit_name(
        &crate::activation::service_unit_name(composite, service),
        instance,
    );
    // No `@`: systemd would take the name for an instance of a template.
    let timer = format!(
        "{}-retire-{}",
        unit.strip_suffix(".service")
            .expect("a service unit name")
            .replace('@', "-"),
        run.invocation
    );
    let mut arguments = vec![
        format!("--unit={timer}"),
        format!("--on-active={retire}"),
        "--timer-property=AccuracySec=1s".into(),
        "--collect".into(),
        "--quiet".into(),
    ];
    let line = hook_line(composite, service, instance, &["retire", &run.invocation])?;
    let line = line
        .strip_prefix('+')
        .context("a host command starts with +")?;
    arguments.extend(line.split(' ').map(str::to_owned));
    host::command(
        "systemd-run",
        &arguments.iter().map(String::as_str).collect::<Vec<_>>(),
    )?;
    Ok(())
}

/// The retire timer: the stop signal, once, to the main process of the run it names, and
/// only while that run is neither target nor candidate. Never SIGKILL.
pub(crate) fn retire(
    composite: &str,
    service: &str,
    instance: &str,
    invocation: &str,
) -> Result<()> {
    let _lock = lock(composite, service)?;
    let place = read_record(composite, service)?
        .with_context(|| format!("no record of the instances of {service}"))?;
    let runs = runs(composite, service)?;
    if place.target == instance
        || place.candidate.as_deref() == Some(instance)
        || runs
            .get(instance)
            .is_none_or(|run| run.invocation != invocation)
    {
        return Ok(());
    }
    let unit = unit_name(
        &crate::activation::service_unit_name(composite, service),
        instance,
    );
    let signal = host::command("systemctl", &["show", "-P", "KillSignal", &unit])?;
    let signal = String::from_utf8_lossy(&signal.stdout).trim().to_owned();
    host::systemctl(&[
        "kill",
        "--kill-whom=main",
        &format!("--signal={signal}"),
        &unit,
    ])?;
    let mut runs = runs;
    if let Some(run) = runs.get_mut(instance) {
        run.signalled = true;
    }
    write_runs(composite, service, &runs)
}

/// `ExecStopPost=`: a candidate that stops is no longer one. A target that leaves by
/// itself while its candidate lives hands over to it; an operator's stop or a shutdown
/// (a pending job) changes nothing, and so does an instance that is no candidate: a
/// rollback may have withdrawn it.
pub(crate) fn stopped(composite: &str, service: &str, instance: &str) -> Result<()> {
    {
        let _lock = lock(composite, service)?;
        let mut runs = runs(composite, service)?;
        runs.remove(instance);
        write_runs(composite, service, &runs)?;
        let mut place = read_record(composite, service)?
            .with_context(|| format!("no record of the instances of {service}"))?;
        // The item's ENV can set SERVICE_RESULT and EXIT_STATUS too, so systemd tells.
        let main = properties(
            &unit_name(
                &crate::activation::service_unit_name(composite, service),
                instance,
            ),
            &["Result", "ExecMainCode", "ExecMainStatus"],
        )?;
        let property = |name: &str| main.get(name).map_or("", String::as_str);
        let result = property("Result");
        // Lack of memory stops a service with SIGTERM, so its status can be 0 too: the
        // result tells. An exit before READY is a "protocol" failure to systemd. Code 1
        // is CLD_EXITED.
        let voluntary = property("ExecMainCode") == "1"
            && property("ExecMainStatus") == "0"
            && (result == "success" || result == "protocol");
        let other = Place::other(instance);
        if place.candidate.as_deref() == Some(instance) {
            place.candidate = None;
            write_record(composite, service, &place)?;
        } else if place.target == instance
            && voluntary
            && place.candidate.as_deref() == Some(other)
            && runs.contains_key(other)
        {
            let unit = unit_name(
                &crate::activation::service_unit_name(composite, service),
                instance,
            );
            let job = host::command("systemctl", &["show", "-P", "Job", &unit])?;
            let job = String::from_utf8_lossy(&job.stdout);
            if job.trim().is_empty() || result == "protocol" {
                place.target = other.to_owned();
                place.candidate = None;
                write_record(composite, service, &place)?;
            }
        }
        if place.target != instance && place.candidate.as_deref() != Some(instance) {
            // Else it restarts only for its condition to refuse it. Queued under the lock,
            // so that the start of a later candidate replaces this stop.
            let unit = unit_name(
                &crate::activation::service_unit_name(composite, service),
                instance,
            );
            if let Err(error) = host::systemctl(&["stop", "--no-block", &unit]) {
                eprintln!("warning: {unit} may restart only to be refused: {error:#}");
            }
        }
    }
    crate::activation::complete_after_release(composite);
    Ok(())
}

/// What converge does with the instances of a generation.
#[derive(Debug, Default)]
pub(crate) struct Plan {
    /// Each instance unit that runs or is about to, and the generation it links into.
    pub(crate) links: BTreeMap<String, PathBuf>,
    /// The target instances, which converge starts.
    pub(crate) targets: BTreeSet<String>,
    /// The services whose instance in the goal differs from their target's.
    pub(crate) handovers: BTreeSet<String>,
    /// The services whose record cannot be read, with why: none of their instances
    /// starts, and the others do.
    pub(crate) unreadable: BTreeMap<String, anyhow::Error>,
}

/// Reads, or for a new service writes, each record: blue is the first target. A
/// candidate that no longer runs is dropped. The target links into `goal` when its text
/// there is the same, else into its own generation.
pub(crate) fn plan(composite: &str, goal: &Path, manifest: &Manifest) -> Result<Plan> {
    let mut plan = Plan::default();
    for (service, units) in services(manifest) {
        let _lock = lock(composite, &service)?;
        let runs = runs(composite, &service)?;
        let record = match read_record(composite, &service) {
            Ok(record) => record,
            Err(error) => {
                plan.unreadable.insert(service, error);
                continue;
            }
        };
        let mut place = match record {
            Some(place) => place,
            None => {
                // Only a first start has no record; an instance that runs without one
                // would run next to the blue one that this would start.
                let running = running(units.values())?;
                if !running.is_empty() {
                    bail!(
                        "{} of {service} in {composite} runs, but the record of its instances ({}) is gone, so cix cannot tell which one is the target; stop it with systemctl stop {}, then run cix up again, which starts {service} afresh as blue",
                        running.join(" and "),
                        record_path(composite, &service).display(),
                        running.join(" ")
                    );
                }
                let place = Place {
                    target: INSTANCES[0].to_owned(),
                    candidate: None,
                    generation: BTreeMap::from([(INSTANCES[0].to_owned(), goal.to_path_buf())]),
                };
                write_record(composite, &service, &place)?;
                place
            }
        };
        if place
            .candidate
            .as_ref()
            .is_some_and(|candidate| !runs.contains_key(candidate))
        {
            place.candidate = None;
            write_record(composite, &service, &place)?;
        }
        let target = &units[&place.target];
        let own = &place.generation[&place.target];
        let source = if same_text(goal, own, target)? {
            goal.to_path_buf()
        } else {
            plan.handovers.insert(service.clone());
            own.clone()
        };
        plan.links.insert(target.clone(), source);
        plan.targets.insert(target.clone());
        for (instance, unit) in &units {
            if *instance != place.target && runs.contains_key(instance) {
                if let Some(generation) = place.generation.get(instance) {
                    plan.links.insert(unit.clone(), generation.clone());
                }
            }
        }
    }
    Ok(plan)
}

/// The units that the running instances of each service of `manifest` require, each in
/// the generation it runs from. Changes nothing, so that a change can be refused before
/// it begins.
pub(crate) fn needs(
    composite: &str,
    manifest: &Manifest,
) -> Result<BTreeMap<String, BTreeSet<String>>> {
    let mut needs = BTreeMap::<String, BTreeSet<String>>::new();
    for (service, units) in services(manifest) {
        // The plan starts no instance of a service whose record cannot be read.
        let Ok(Some(place)) = read_record(composite, &service) else {
            continue;
        };
        for instance in runs(composite, &service)?.keys() {
            let (Some(generation), Some(unit)) =
                (place.generation.get(instance), units.get(instance))
            else {
                continue;
            };
            needs.entry(service.clone()).or_default().extend(
                crate::activation::unit_text(generation, unit)?
                    .iter()
                    .filter_map(|line| line.strip_prefix("Requires="))
                    .flat_map(|value| value.split(' ').map(str::to_owned)),
            );
        }
    }
    Ok(needs)
}

/// The units of `units` that run, start, stop or wait to restart.
fn running<'a>(units: impl IntoIterator<Item = &'a String>) -> Result<Vec<String>> {
    let mut running = Vec::new();
    for unit in units {
        let output = host::command(
            "systemctl",
            &["show", "-p", "ActiveState", "-p", "SubState", unit],
        )?;
        let output = String::from_utf8_lossy(&output.stdout);
        let idle = output
            .lines()
            .any(|line| matches!(line, "ActiveState=inactive" | "ActiveState=failed"))
            && !output.lines().any(|line| line == "SubState=auto-restart");
        if !idle {
            running.push(unit.clone());
        }
    }
    Ok(running)
}

fn same_text(one: &Path, other: &Path, unit: &str) -> Result<bool> {
    Ok(one == other
        || crate::activation::unit_text(one, unit)? == crate::activation::unit_text(other, unit)?)
}

/// CIP-116 §3.4: nothing that cix restarts takes an instance along.
pub(crate) fn refuse_restarts_under(
    needs: &BTreeMap<String, BTreeSet<String>>,
    restarts: &BTreeSet<String>,
) -> Result<()> {
    for (service, needs) in needs {
        let taken = needs.intersection(restarts).cloned().collect::<Vec<_>>();
        if !taken.is_empty() {
            bail!(
                "this change restarts {}, which the running instances of {service} need, and a restart would take them along; with handover cix refuses such a change (CIP-116)",
                taken.join(" ")
            );
        }
    }
    Ok(())
}

/// At a commit of `goal`: each target whose text there is the same now counts as
/// running `goal`, and records of services that `goal` no longer hands over go.
pub(crate) fn advance(composite: &str, goal: &Path, manifest: &Manifest) -> Result<()> {
    let services = services(manifest);
    for (service, units) in &services {
        let _lock = lock(composite, service)?;
        let Some(mut place) = read_record(composite, service)? else {
            continue;
        };
        let own = place.generation[&place.target].clone();
        if place.candidate.is_none() && same_text(goal, &own, &units[&place.target])? && own != goal
        {
            place
                .generation
                .insert(place.target.clone(), goal.to_path_buf());
            write_record(composite, service, &place)?;
        }
    }
    let recorded = records(composite)?;
    for service in forgotten(recorded.keys(), &services) {
        let path = record_path(composite, service);
        fs::remove_file(&path).with_context(|| format!("removing {}", path.display()))?;
    }
    Ok(())
}

/// Makes the other instance of each service in `services` its candidate, from `goal`,
/// and returns those units with the generation they link into. The record is written
/// before any of them starts.
pub(crate) fn begin(
    composite: &str,
    goal: &Path,
    services: &BTreeSet<String>,
) -> Result<BTreeMap<String, PathBuf>> {
    let mut candidates = BTreeMap::new();
    for service in services {
        let _lock = lock(composite, service)?;
        let mut place = read_record(composite, service)?
            .with_context(|| format!("no record of the instances of {service}"))?;
        let other = Place::other(&place.target);
        if runs(composite, service)?.contains_key(other) {
            bail!("{other} of {service} still runs, so it cannot start as the new version");
        }
        // A run of this colour that ended without its stop hook would make the
        // condition take the new candidate for one that already exited.
        let mut recorded = recorded_runs(composite, service)?;
        if recorded.remove(other).is_some() {
            write_runs(composite, service, &recorded)?;
        }
        place.candidate = Some(other.to_owned());
        place
            .generation
            .insert(other.to_owned(), goal.to_path_buf());
        write_record(composite, service, &place)?;
        candidates.insert(
            unit_name(
                &crate::activation::service_unit_name(composite, service),
                other,
            ),
            goal.to_path_buf(),
        );
    }
    Ok(candidates)
}

/// Each candidate stops being one, so that its `READY` changes nothing; returns their
/// units, for the caller to stop, with the generation each was to run.
pub(crate) fn withdraw(composite: &str) -> Result<BTreeMap<String, PathBuf>> {
    let mut units = BTreeMap::new();
    for service in records(composite)?.into_keys() {
        let _lock = lock(composite, &service)?;
        let Some(mut place) = read_record(composite, &service)? else {
            continue;
        };
        if let Some(candidate) = place.candidate.take() {
            write_record(composite, &service, &place)?;
            units.insert(
                unit_name(
                    &crate::activation::service_unit_name(composite, &service),
                    &candidate,
                ),
                place.generation[&candidate].clone(),
            );
        }
    }
    Ok(units)
}

/// An up or a rollback during an overlap is refused (CIP-116 §3.4): while a candidate
/// runs, or while the instance that handed over has not left yet.
/// A record that cannot be read is left to the plan, which starts the other services.
pub(crate) fn refuse_overlap(composite: &str) -> Result<()> {
    for (service, place) in readable_records(composite)?.0 {
        let other = Place::other(&place.target);
        if !runs(composite, &service)?.contains_key(other) {
            continue;
        }
        if place.candidate.as_deref() == Some(other) {
            bail!(
                "{service} of {composite} is handing over from {} to {other}; wait for its READY, or run cix rollback {composite} to stop {other}",
                place.target
            );
        }
        let unit = unit_name(
            &crate::activation::service_unit_name(composite, &service),
            other,
        );
        if runs(composite, &service)?
            .get(other)
            .is_some_and(|run| run.signalled)
        {
            bail!(
                "{other} of {service} in {composite} got its stop signal at handover.retire and still runs; {STOP_SIGNAL_IGNORED}; a next version can start once systemctl stop {unit} has ended it"
            );
        }
        bail!(
            "{other} of {service} in {composite} still runs after it handed over to {}; a next version can start only once it has left: by itself, at handover.retire, or with systemctl stop {unit}",
            place.target
        );
    }
    Ok(())
}

/// The instances that run although they are neither target nor candidate: each
/// handed over and has not left yet.
pub(crate) fn leaving(composite: &str) -> Result<BTreeSet<String>> {
    let mut units = BTreeSet::new();
    for (service, place) in records(composite)? {
        for instance in runs(composite, &service)?.into_keys() {
            if instance != place.target && place.candidate.as_deref() != Some(instance.as_str()) {
                units.insert(unit_name(
                    &crate::activation::service_unit_name(composite, &service),
                    &instance,
                ));
            }
        }
    }
    Ok(units)
}

/// `cix rollback --stop-first`: stops both instances of each service whose instance in
/// `goal` differs from its target's, and makes the other colour the target, from `goal`.
/// Its start then comes with a gap, but needs no lease from the stopped one. Returns
/// the units it stopped, for the caller to wait on outside the locks.
pub(crate) fn stop_first(composite: &str, goal: &Path) -> Result<BTreeSet<String>> {
    let manifest = crate::activation::load_manifest(goal)?;
    let mut units = BTreeSet::new();
    for (service, instances) in services(&manifest) {
        let _lock = lock(composite, &service)?;
        let Some(mut place) = read_record(composite, &service)? else {
            continue;
        };
        let target = &instances[&place.target];
        if same_text(goal, &place.generation[&place.target], target)? {
            continue;
        }
        units.extend(instances.values().cloned());
        let other = Place::other(&place.target).to_owned();
        place.generation.insert(other.clone(), goal.to_path_buf());
        place.target = other;
        place.candidate = None;
        write_record(composite, &service, &place)?;
    }
    Ok(units)
}

/// For `cix compose diff`: the generation each instance unit of `composite` runs from,
/// the target's from its record, `None` for the other colour.
pub(crate) fn sources(composite: &str) -> Result<BTreeMap<String, Option<PathBuf>>> {
    let mut sources = BTreeMap::new();
    for (service, place) in records(composite)? {
        let unit = crate::activation::service_unit_name(composite, &service);
        for instance in INSTANCES {
            let source = (instance == place.target).then(|| place.generation[instance].clone());
            sources.insert(unit_name(&unit, instance), source);
        }
    }
    Ok(sources)
}

/// Why an instance can outlive the one stop signal that `retire` sends.
const STOP_SIGNAL_IGNORED: &str =
    "a program that is process 1 of its own PID namespace ignores SIGTERM unless it handles it";

/// For `cix ps`: what `instance` of a service is (target, candidate, or leaving after it
/// handed over), and a warning when an overlap lasts longer than `within` or `retire`.
pub(crate) fn role(
    composite: &str,
    service: &str,
    instance: &str,
) -> Result<Option<(&'static str, Option<String>)>> {
    let Some(place) = read_record(composite, service)? else {
        return Ok(None);
    };
    if place.target == instance {
        return Ok(Some(("target", None)));
    }
    let Some(run) = runs(composite, service)?.remove(instance) else {
        return Ok(None);
    };
    let unit = crate::activation::service_unit_name(composite, service);
    if run.signalled {
        return Ok(Some((
            "leaving, stop signal sent",
            Some(format!(
                "{instance} of {service} in {composite} got its stop signal at handover.retire and still runs; {STOP_SIGNAL_IGNORED}; systemctl stop {} ends it",
                unit_name(&unit, instance)
            )),
        )));
    }
    let handover = crate::activation::load_manifest(&place.generation[&place.target])?
        .services
        .get(service)
        .and_then(|service| service.handover.clone());
    let (role, since, limit) = if place.candidate.as_deref() == Some(instance) {
        let since = monotonic(
            &unit_name(&unit, instance),
            "InactiveExitTimestampMonotonic",
        )?;
        (
            "candidate",
            since,
            handover.as_ref().map(|handover| handover.within.clone()),
        )
    } else {
        let since = monotonic(
            &unit_name(&unit, &place.target),
            "ActiveEnterTimestampMonotonic",
        )?;
        let limit = handover.map(|handover| handover.retire.unwrap_or(handover.within));
        ("leaving", since, limit)
    };
    let uptime = fs::read_to_string("/proc/uptime").context("reading /proc/uptime")?;
    let now = uptime
        .split_whitespace()
        .next()
        .and_then(|seconds| seconds.parse::<f64>().ok())
        .context("parsing /proc/uptime")?;
    let lasted = std::time::Duration::from_secs_f64((now - since.as_secs_f64()).max(0.0));
    let warning = match limit {
        Some(limit) if lasted > cix_manifest::parse_duration(&limit)? => Some(format!(
            "{instance} of {service} in {composite} has been the {role} for {}, longer than {limit}",
            cix_manifest::format_duration(lasted)
        )),
        _ => None,
    };
    Ok(Some((role, warning)))
}

/// `names` of `unit`, as systemd has them now.
fn properties(unit: &str, names: &[&str]) -> Result<BTreeMap<String, String>> {
    let mut arguments = vec!["show"];
    for name in names {
        arguments.extend(["-p", name]);
    }
    arguments.push(unit);
    let output = host::command("systemctl", &arguments)?;
    // systemctl prints properties in its own order, not in the order asked for.
    Ok(String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| line.split_once('='))
        .map(|(name, value)| (name.to_owned(), value.to_owned()))
        .collect())
}

fn monotonic(unit: &str, property: &str) -> Result<std::time::Duration> {
    let output = host::command("systemctl", &["show", "-P", property, unit])?;
    let microseconds = String::from_utf8_lossy(&output.stdout)
        .trim()
        .parse::<u64>()
        .with_context(|| format!("reading {property} of {unit}"))?;
    Ok(std::time::Duration::from_micros(microseconds))
}

/// Every generation a record names: an instance may run from it.
pub(crate) fn generations(composite: &str) -> Result<BTreeSet<PathBuf>> {
    Ok(records(composite)?
        .into_values()
        .flat_map(|place| place.generation.into_values())
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_record_file_names_its_service_and_no_other() {
        let names = ["my-api", "tier/api", "a-b/c", "a/b-c", "plain"];
        for name in names {
            assert_eq!(record_service(&record_file(name)).as_deref(), Some(name));
        }
        assert_ne!(record_file("a-b/c"), record_file("a/b-c"));
        assert_eq!(record_service("my-api.lock"), None);
        let services = names
            .iter()
            .map(|name| (name.to_string(), BTreeMap::new()))
            .collect::<BTreeMap<_, _>>();
        let recorded = names
            .iter()
            .filter_map(|name| record_service(&record_file(name)))
            .chain(["gone-one".to_owned()])
            .collect::<Vec<_>>();
        assert_eq!(forgotten(&recorded, &services), vec!["gone-one"]);
    }

    #[test]
    fn an_instance_keeps_what_the_service_shares_and_owns_its_run_directory() {
        let service = "[Unit]\nDescription=cix run: alerts\nStartLimitIntervalSec=0\nPartOf=cix-w.target\n\n[Service]\nType=notify\nRestart=on-failure\nRestartSec=1s\nTimeoutStartSec=30s\nDynamicUser=yes\nStateDirectory=cix-w-alerts cix-w-alerts/var/lib/alerts\nBindPaths=/var/lib/cix-w-alerts/var/lib/alerts:/var/lib/alerts\nRuntimeDirectory=cix-w-alerts/run/alerts cix-w-alertsx/run/a\nBindPaths=/run/cix-w-alerts/run/alerts:/run/alerts\nBindPaths=/run/cix-w-edge-db:/run/db:rbind\nExecStart=\"/nix/store/x/bin/alerts\"\n";
        let text = render(service, "cix-w-alerts", "green");
        assert_eq!(
            text,
            "[Unit]\nStartLimitIntervalSec=0\nDescription=cix run: alerts (green)\nPartOf=cix-w.target\n\n[Service]\nType=notify\nRestartSec=1s\nDynamicUser=yes\nStateDirectory=cix-w-alerts cix-w-alerts/var/lib/alerts\nBindPaths=/var/lib/cix-w-alerts/var/lib/alerts:/var/lib/alerts\nRuntimeDirectory=cix-w-alerts@green/run/alerts cix-w-alertsx/run/a\nBindPaths=/run/cix-w-alerts@green/run/alerts:/run/alerts\nBindPaths=/run/cix-w-edge-db:/run/db:rbind\nExecStart=\"/nix/store/x/bin/alerts\"\nRestart=always\nTimeoutStartSec=infinity\n"
        );
        assert_eq!(
            unit_name("cix-w-alerts.service", "blue"),
            "cix-w-alerts@blue.service"
        );
    }

    #[test]
    fn an_instance_reads_its_role_from_a_file_it_needs_and_runs_its_hooks_as_host_commands() {
        let properties = unit_properties("w", "tier-a/api", "green").unwrap();
        let value = |name: &str| {
            properties
                .iter()
                .find(|(key, _)| key == name)
                .map(|(_, value)| value.as_str())
                .unwrap()
        };
        assert_eq!(
            value("EnvironmentFile"),
            "/run/cix-compose/w/instances/tier+a-api@green.env"
        );
        assert_eq!(value("Environment"), "CIX_INSTANCE=green");
        let binary = std::env::current_exe().unwrap().display().to_string();
        assert_eq!(
            value("ExecCondition"),
            format!("+{binary} instance-hook w tier-a/api green condition")
        );
        assert_eq!(
            value("ExecStartPost"),
            format!("-+{binary} instance-hook w tier-a/api green ready")
        );
        assert_eq!(
            value("ExecStopPost"),
            format!("-+{binary} instance-hook w tier-a/api green stopped")
        );
        assert!(unit_properties("w", "a b", "green").is_err());
        assert!(unit_properties("w", "a%n", "green").is_err());
    }
}
