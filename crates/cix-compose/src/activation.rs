//! Moving a composite's links in `/run` from the units that run now to those
//! of one generation, as a transaction.
//!
//! The links themselves are the record of what runs: a link belongs to a
//! composite when it points into any generation of that composite. Before the
//! first change a transition writes a journal of the links it found, so a run
//! that is killed halfway leaves the last consistent state behind for the next
//! one to compare with and to return to.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::ErrorKind,
    os::unix::fs::symlink,
    path::{Path, PathBuf},
    thread,
    time::{Duration, Instant},
};

use anyhow::{bail, Context, Result};
use cix_run::closed_root::{
    options_for_unit, prepare as prepare_closed_root, remove as remove_closed_root,
};
use serde::{Deserialize, Serialize};

use crate::{
    generation::{Manifest, UnitKind},
    host::{command, jobs_of, parse_time_span, systemctl, unit_properties, Lock},
    unit_path, Compose,
};

/// A started service counts as up once it has run for one restart delay, and
/// at least this long, without failing or restarting.
const SETTLE_MINIMUM: Duration = Duration::from_secs(1);
const SETTLE_POLL: Duration = Duration::from_millis(250);
const WAIT_NOTICE: Duration = Duration::from_secs(5);

pub(crate) struct Layout {
    pub(crate) units: PathBuf,
    pub(crate) legacy_units: PathBuf,
    pub(crate) network: PathBuf,
    pub(crate) store: PathBuf,
    pub(crate) journals: PathBuf,
}

impl Layout {
    pub(crate) fn system() -> Self {
        Self {
            units: "/run/systemd/system".into(),
            legacy_units: "/etc/systemd/system".into(),
            network: "/run/systemd/network".into(),
            store: "/nix/store".into(),
            journals: "/run/cix-compose".into(),
        }
    }

    fn journal(&self, name: &str) -> PathBuf {
        self.journals.join(format!("{name}.json"))
    }
}

/// Unit or network-fragment name mapped to the generation its link points into.
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct Links {
    #[serde(default)]
    pub(crate) units: BTreeMap<String, PathBuf>,
    #[serde(default)]
    pub(crate) network: BTreeMap<String, PathBuf>,
}

impl Links {
    pub(crate) fn is_empty(&self) -> bool {
        self.units.is_empty() && self.network.is_empty()
    }

    pub(crate) fn generations(&self) -> BTreeSet<PathBuf> {
        self.units
            .values()
            .chain(self.network.values())
            .cloned()
            .collect()
    }
}

/// The last consistent state: what was linked, and which of those units were
/// active, before the transition that wrote it.
#[derive(Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Journal {
    links: Links,
    active: BTreeSet<String>,
}

/// Whether `target` is `<store>/<hash>-cix-compose-<name>-generation/<kind>/<file>`.
fn owned_generation(
    layout: &Layout,
    name: &str,
    kind: &str,
    file: &str,
    target: &Path,
) -> Option<PathBuf> {
    let generation = target.parent()?.parent()?;
    if target.file_name()?.to_str()? != file
        || target.parent()?.file_name()?.to_str()? != kind
        || generation.parent()? != layout.store
    {
        return None;
    }
    let base = generation.file_name()?.to_str()?;
    let (hash, rest) = base.split_at_checked(33)?;
    (hash.ends_with('-') && rest == format!("cix-compose-{name}-generation"))
        .then(|| generation.to_path_buf())
}

fn scan(
    layout: &Layout,
    directory: &Path,
    name: &str,
    kind: &str,
) -> Result<BTreeMap<String, PathBuf>> {
    let mut links = BTreeMap::new();
    let entries = match fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(links),
        Err(error) => {
            return Err(error).with_context(|| format!("listing {}", directory.display()))
        }
    };
    for entry in entries {
        let entry = entry?;
        if !entry.file_type()?.is_symlink() {
            continue;
        }
        let Some(file) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        let target = fs::read_link(entry.path())?;
        if let Some(generation) = owned_generation(layout, name, kind, &file, &target) {
            links.insert(file, generation);
        }
    }
    Ok(links)
}

pub(crate) fn linked(layout: &Layout, name: &str) -> Result<Links> {
    Ok(Links {
        units: scan(layout, &layout.units, name, "units")?,
        network: scan(layout, &layout.network, name, "network")?,
    })
}

fn read_journal(layout: &Layout, name: &str) -> Result<Option<Journal>> {
    let path = layout.journal(name);
    match fs::read(&path) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map(Some)
            .with_context(|| format!("parsing {}", path.display())),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).with_context(|| format!("reading {}", path.display())),
    }
}

fn write_journal(layout: &Layout, name: &str, journal: &Journal) -> Result<()> {
    fs::create_dir_all(&layout.journals)
        .with_context(|| format!("creating {}", layout.journals.display()))?;
    let temporary =
        tempfile::NamedTempFile::new_in(&layout.journals).context("creating activation journal")?;
    serde_json::to_writer_pretty(temporary.reopen()?, journal)?;
    temporary
        .persist(layout.journal(name))
        .context("saving activation journal")?;
    Ok(())
}

pub(crate) fn clear_journal(layout: &Layout, name: &str) -> Result<()> {
    match fs::remove_file(layout.journal(name)) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).context("removing activation journal"),
    }
}

/// The open change of composite `name`, written before its first link
/// changes if no earlier run left one. It is removed only once the host
/// matches `active` again, so a killed or failed run always leaves it.
fn open_change(layout: &Layout, name: &str, now: &Links) -> Result<(Journal, bool)> {
    if let Some(journal) = read_journal(layout, name)? {
        eprintln!(
            "warning: an earlier cix run on {name} did not finish; repairing what it left behind"
        );
        return Ok((journal, true));
    }
    let journal = Journal {
        links: now.clone(),
        active: running(&now.units.keys().cloned().collect())?,
    };
    write_journal(layout, name, &journal)?;
    Ok((journal, false))
}

fn running(units: &BTreeSet<String>) -> Result<BTreeSet<String>> {
    let units = units.iter().map(String::as_str).collect::<Vec<_>>();
    Ok(unit_properties(&units, &["ActiveState"])?
        .into_iter()
        .zip(&units)
        .filter(|(properties, _)| {
            properties.get("ActiveState").map(String::as_str) == Some("active")
        })
        .map(|(_, unit)| (*unit).to_owned())
        .collect())
}

pub(crate) fn load_manifest(generation: &Path) -> Result<Manifest> {
    let path = generation.join("manifest.json");
    let contents = fs::read(&path).with_context(|| format!("reading {}", path.display()))?;
    serde_json::from_slice(&contents).with_context(|| format!("parsing {}", path.display()))
}

/// A unit file without its `Before=` lines: edge, shared-directory and netns
/// units list their members there, and a new member alone must not restart
/// the others. The daemon reload applies the new order.
fn unit_text(generation: &Path, unit: &str) -> Result<Vec<String>> {
    let path = generation.join("units").join(unit);
    Ok(fs::read_to_string(&path)
        .with_context(|| format!("reading {}", path.display()))?
        .lines()
        .filter(|line| !line.starts_with("Before="))
        .map(str::to_owned)
        .collect())
}

#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Changes {
    pub(crate) removed: BTreeSet<String>,
    pub(crate) changed: BTreeSet<String>,
    pub(crate) added: BTreeSet<String>,
}

/// Compares the units of `goal` with every state that may be loaded: the
/// links, and the links from before an open change. A unit counts as changed
/// when any of them differs.
pub(crate) fn changes(
    sources: &[&Links],
    goal: &Path,
    goal_manifest: &Manifest,
) -> Result<Changes> {
    let mut changes = Changes::default();
    for unit in sources.iter().flat_map(|links| links.units.keys()) {
        if !goal_manifest.units.contains_key(unit) {
            changes.removed.insert(unit.clone());
        }
    }
    for unit in goal_manifest.units.keys() {
        let wanted = unit_text(goal, unit)?;
        let mut present = false;
        let mut differs = false;
        for generation in sources.iter().filter_map(|links| links.units.get(unit)) {
            present = true;
            differs |= unit_text(generation, unit)? != wanted;
        }
        if differs {
            changes.changed.insert(unit.clone());
        } else if !present {
            changes.added.insert(unit.clone());
        }
    }
    Ok(changes)
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Mode {
    /// `up` and `rollback`: wait until the units are up, and on a failure
    /// return to `active`.
    Transaction,
    /// `activate`: the goal is `active` itself. Start jobs are queued without
    /// waiting, so that a service that takes long to get ready holds neither
    /// the host lock nor the boot.
    Activate,
}

/// Links, loads and starts generation `goal` of composite `name`, restarting
/// what differs from what may run and the services in `rotated`, then runs
/// `commit`, which moves `active` to `goal`. In a [`Mode::Transaction`] a
/// failure in either returns to `active`.
pub(crate) fn transition(
    layout: &Layout,
    host: &Lock,
    name: &str,
    goal: &Path,
    rotated: &BTreeSet<String>,
    mode: Mode,
    commit: impl FnOnce() -> Result<()>,
) -> Result<()> {
    refuse_legacy_links(layout, name)?;
    verify_generation(goal)?;
    let manifest = load_manifest(goal)?;
    if manifest.name != name {
        bail!(
            "generation {} belongs to composite {:?}, expected {name:?}",
            goal.display(),
            manifest.name
        );
    }
    let now = linked(layout, name)?;
    let (journal, unfinished) = open_change(layout, name, &now)?;
    if unfinished {
        cancel_stale_jobs(&journal.links, &now)?;
    }
    let mut touched = BTreeSet::new();
    let plan = Plan {
        name,
        goal,
        manifest: &manifest,
        sources: [&now, &journal.links],
        rotated,
        mode,
    };
    let result = forward(layout, host, &plan, &mut touched).and_then(|()| commit());
    let Err(error) = result else {
        return clear_journal(layout, name);
    };
    if mode == Mode::Activate {
        return Err(error);
    }
    let active = crate::host::active_generation(name)?;
    match restore(layout, host, name, &journal, &now, goal, active.as_deref(), &touched) {
        Ok(()) => {
            clear_journal(layout, name)?;
            Err(error.context(match &active {
                None => "activation failed; removed what it had linked".to_owned(),
                Some(active) => format!(
                    "activation failed; returned to the active generation {}",
                    active.display()
                ),
            }))
        }
        Err(restore_error) => Err(error.context(format!(
            "activation failed, and returning to the active generation failed too: {restore_error:#}; run cix up or cix rollback again to repair"
        ))),
    }
}

struct Plan<'a> {
    name: &'a str,
    goal: &'a Path,
    manifest: &'a Manifest,
    sources: [&'a Links; 2],
    rotated: &'a BTreeSet<String>,
    mode: Mode,
}

/// Holds the host lock while links change, and lets go of it while it waits
/// for units to stop or start.
fn forward(
    layout: &Layout,
    host: &Lock,
    plan: &Plan,
    touched: &mut BTreeSet<String>,
) -> Result<()> {
    let Plan {
        name,
        goal,
        manifest,
        sources,
        rotated,
        mode,
    } = *plan;
    let changes = changes(&sources, goal, manifest)?;
    apply_sysusers(name, goal)?;
    prepare_closed_roots(manifest)?;

    touched.extend(changes.removed.iter().cloned());
    stop(host, &changes.removed)?;
    for unit in &changes.removed {
        unlink(&layout.units, unit)?;
    }
    let removed_from = changes
        .removed
        .iter()
        .flat_map(|unit| sources.map(|links| links.units.get(unit)))
        .flatten()
        .cloned()
        .collect::<BTreeSet<_>>();
    for generation in removed_from {
        cleanup_edge_destinations(&generation)?;
    }
    for unit in manifest.units.keys() {
        link(layout, &layout.units, name, "units", unit, goal)?;
    }
    let network_before = sources
        .iter()
        .flat_map(|links| links.network.keys())
        .collect::<BTreeSet<_>>();
    for fragment in &network_before {
        if !manifest.network_files.contains(*fragment) {
            unlink(&layout.network, fragment)?;
        }
    }
    for fragment in &manifest.network_files {
        link(layout, &layout.network, name, "network", fragment, goal)?;
    }
    touched.extend(changes.added.iter().cloned());
    systemctl(&["daemon-reload"])?;
    reload_network(
        !manifest.network_files.is_empty(),
        !network_before.is_empty(),
    )?;

    let (infrastructure, services) = restart_plan(name, manifest, &changes.changed, rotated);
    touched.extend(infrastructure.iter().cloned());
    touched.extend(services.iter().cloned());
    let services_of_goal = long_running(manifest);
    let before = unit_properties(
        &as_strs(&services_of_goal),
        &["ActiveState", "ExecMainStartTimestampMonotonic"],
    )?;
    let target = format!("cix-{name}.target");
    // Jobs are queued without waiting, so that a unit a killed run left
    // activating cannot hold up the restart that replaces it; a transaction
    // then waits for the queue.
    host.released(|| -> Result<()> {
        systemctl(&["start", "--no-block", &target])?;
        restart(&infrastructure)?;
        restart(&services)?;
        if mode == Mode::Activate {
            return Ok(());
        }
        let started = services_of_goal
            .iter()
            .zip(&before)
            .filter(|(unit, properties)| {
                services.contains(*unit)
                    || properties.get("ActiveState").map(String::as_str) != Some("active")
            })
            .map(|(unit, properties)| {
                let since = properties
                    .get("ExecMainStartTimestampMonotonic")
                    .cloned()
                    .unwrap_or_default();
                (unit.clone(), since)
            })
            .collect::<BTreeMap<_, _>>();
        wait_for_jobs(manifest)?;
        let failed = settle_failures(manifest, &started)?;
        if !failed.is_empty() {
            bail!(
                "these units are not up after activation: {}",
                failed.into_iter().collect::<Vec<_>>().join(" ")
            );
        }
        Ok(())
    })?
}

fn long_running(manifest: &Manifest) -> Vec<String> {
    manifest
        .units
        .keys()
        .filter(|unit| is_long_running(manifest, unit))
        .cloned()
        .collect()
}

fn as_strs(units: &[String]) -> Vec<&str> {
    units.iter().map(String::as_str).collect()
}

fn is_long_running(manifest: &Manifest, unit: &str) -> bool {
    manifest
        .units
        .get(unit)
        .is_some_and(|entry| entry.kind == UnitKind::Service && !entry.scheduled)
}

/// Units whose failure fails an activation, and that a return may restart: all
/// but the target, the slice, and services that only a timer starts.
fn is_started_by_target(manifest: &Manifest, unit: &str) -> bool {
    manifest
        .units
        .get(unit)
        .is_some_and(|entry| match entry.kind {
            UnitKind::Slice | UnitKind::Target => false,
            UnitKind::Service => !entry.scheduled,
            _ => true,
        })
}

fn restart(units: &BTreeSet<String>) -> Result<()> {
    if units.is_empty() {
        return Ok(());
    }
    let mut arguments = vec!["restart", "--no-block"];
    arguments.extend(units.iter().map(String::as_str));
    systemctl(&arguments)
}

/// Stops `units` without holding the host lock: a long stop timeout must not
/// hold up other composites.
fn stop(host: &Lock, units: &BTreeSet<String>) -> Result<()> {
    if units.is_empty() {
        return Ok(());
    }
    let mut ordered = units.iter().map(String::as_str).collect::<Vec<_>>();
    ordered.sort_by_key(|unit| stop_order(unit));
    let mut arguments = vec!["stop"];
    arguments.extend(ordered);
    host.released(|| {
        let _ = systemctl(&arguments);
    })
}

fn restart_plan(
    name: &str,
    manifest: &Manifest,
    changed: &BTreeSet<String>,
    rotated: &BTreeSet<String>,
) -> (BTreeSet<String>, BTreeSet<String>) {
    let mut infrastructure = BTreeSet::new();
    let mut services = BTreeSet::new();
    for unit in changed {
        let entry = &manifest.units[unit];
        match entry.kind {
            UnitKind::Edge | UnitKind::Timer | UnitKind::Proxy => {
                infrastructure.insert(unit.clone());
            }
            UnitKind::Socket => {
                infrastructure.insert(unit.clone());
                if let Some(service) = &entry.service {
                    services.insert(service_unit_name(name, service));
                    infrastructure.extend(
                        manifest
                            .units
                            .iter()
                            .filter(|(_, candidate)| {
                                candidate.kind == UnitKind::Proxy
                                    && candidate.service.as_ref() == Some(service)
                            })
                            .map(|(proxy, _)| proxy.clone()),
                    );
                }
            }
            UnitKind::Netns => {
                infrastructure.insert(unit.clone());
                if let Some(pod) = manifest.pods.values().find(|pod| pod.unit == *unit) {
                    services.extend(pod.members.iter().cloned());
                }
            }
            UnitKind::Service if !entry.scheduled => {
                services.insert(unit.clone());
            }
            UnitKind::Service | UnitKind::Slice | UnitKind::Target => {}
        }
    }
    for service in rotated {
        let unit = service_unit_name(name, service);
        if is_long_running(manifest, &unit) {
            services.insert(unit);
        }
    }
    (infrastructure, services)
}

/// Waits until no unit of `manifest` has a job left: with `READINESS`, a
/// start job ends when the probe passed. There is no time limit here; each
/// unit's own start timeout bounds it.
fn wait_for_jobs(manifest: &Manifest) -> Result<()> {
    let units = manifest.units.keys().cloned().collect::<BTreeSet<_>>();
    let started = Instant::now();
    let mut announced = false;
    loop {
        let jobs = jobs_of(&units)?;
        if jobs.is_empty() {
            return Ok(());
        }
        if !announced && started.elapsed() > WAIT_NOTICE {
            eprintln!(
                "waiting for {} start jobs of {} to finish",
                jobs.len(),
                manifest.name
            );
            announced = true;
        }
        thread::sleep(SETTLE_POLL);
    }
}

/// Units that are not up. Any unit the target starts must not be failed. A
/// service in `started` (mapped to its main-process start time before) must
/// run for one restart delay, at least [`SETTLE_MINIMUM`], without a restart,
/// and be active at the end, unless it ran and exited with status 0.
fn settle_failures(
    manifest: &Manifest,
    started: &BTreeMap<String, String>,
) -> Result<BTreeSet<String>> {
    let units = manifest
        .units
        .keys()
        .filter(|unit| is_started_by_target(manifest, unit))
        .cloned()
        .collect::<Vec<_>>();
    let properties = [
        "ActiveState",
        "SubState",
        "Result",
        "NRestarts",
        "RestartUSec",
        "ExecMainStartTimestampMonotonic",
    ];
    let read = || unit_properties(&as_strs(&units), &properties);
    let first = read()?;
    let settle = first
        .iter()
        .zip(&units)
        .filter(|(_, unit)| started.contains_key(*unit))
        .filter_map(|(values, _)| {
            values
                .get("RestartUSec")
                .and_then(|span| parse_time_span(span))
        })
        .max()
        .unwrap_or_default()
        .max(SETTLE_MINIMUM);
    let deadline = Instant::now()
        + if started.is_empty() {
            Duration::ZERO
        } else {
            settle
        };
    loop {
        let current = read()?;
        let done = Instant::now() >= deadline;
        let mut failed = BTreeSet::new();
        for ((now, then), unit) in current.iter().zip(&first).zip(&units) {
            let value = |key: &str| now.get(key).map(String::as_str).unwrap_or_default();
            let mut down = value("ActiveState") == "failed";
            if let Some(since) = started.get(unit) {
                let exited_cleanly = value("ActiveState") == "inactive"
                    && value("Result") == "success"
                    && value("ExecMainStartTimestampMonotonic") != since;
                down |= value("SubState") == "auto-restart"
                    || now.get("NRestarts") != then.get("NRestarts")
                    || (done && value("ActiveState") != "active" && !exited_cleanly);
            }
            if down {
                failed.insert(unit.clone());
            }
        }
        if !failed.is_empty() || done {
            return Ok(failed);
        }
        thread::sleep(SETTLE_POLL);
    }
}

/// Jobs a killed run left queued, such as a start that waits for readiness,
/// would otherwise hold up the run that repairs it.
fn cancel_stale_jobs(before: &Links, now: &Links) -> Result<()> {
    let units = before
        .units
        .keys()
        .chain(now.units.keys())
        .cloned()
        .collect();
    let jobs = jobs_of(&units)?;
    if jobs.is_empty() {
        return Ok(());
    }
    let mut arguments = vec!["cancel"];
    arguments.extend(jobs.iter().map(String::as_str));
    let _ = systemctl(&arguments);
    Ok(())
}

/// Returns the host to `active`, or, with nothing active, removes every unit
/// of the composite. A unit of `active` that is new, that differs from any
/// state that may have run, or that this run touched, restarts; one that was
/// linked but not running before the open change is stopped again.
#[allow(clippy::too_many_arguments)]
fn restore(
    layout: &Layout,
    host: &Lock,
    name: &str,
    journal: &Journal,
    found: &Links,
    goal: &Path,
    active: Option<&Path>,
    touched: &BTreeSet<String>,
) -> Result<()> {
    let now = linked(layout, name)?;
    let sources = [&now, &journal.links, found];
    let Some(active) = active else {
        let all = sources
            .iter()
            .flat_map(|links| links.units.keys())
            .cloned()
            .collect::<BTreeSet<_>>();
        let _ = systemctl(&["stop", &format!("cix-{name}.target")]);
        stop(host, &all)?;
        for unit in &all {
            unlink(&layout.units, unit)?;
        }
        for fragment in now.network.keys() {
            unlink(&layout.network, fragment)?;
        }
        systemctl(&["daemon-reload"])?;
        reset_failed(&all);
        reload_network(false, !now.network.is_empty())?;
        let mut generations = sources
            .iter()
            .flat_map(|links| links.generations())
            .collect::<BTreeSet<_>>();
        generations.insert(goal.to_path_buf());
        for generation in generations {
            cleanup_edge_destinations(&generation)?;
            remove_closed_roots(&load_manifest(&generation)?)?;
        }
        return Ok(());
    };
    let manifest = load_manifest(active)?;
    let changes = changes(&sources, active, &manifest)?;
    stop(host, &changes.removed)?;
    for unit in &changes.removed {
        unlink(&layout.units, unit)?;
    }
    for unit in manifest.units.keys() {
        link(layout, &layout.units, name, "units", unit, active)?;
    }
    for fragment in now.network.keys() {
        if !manifest.network_files.contains(fragment) {
            unlink(&layout.network, fragment)?;
        }
    }
    for fragment in &manifest.network_files {
        link(layout, &layout.network, name, "network", fragment, active)?;
    }
    systemctl(&["daemon-reload"])?;
    reset_failed(&changes.removed);
    reload_network(!manifest.network_files.is_empty(), !now.network.is_empty())?;
    let wanted = manifest
        .units
        .keys()
        .filter(|unit| is_started_by_target(&manifest, unit))
        .cloned()
        .collect::<BTreeSet<_>>();
    let halted = wanted
        .iter()
        .filter(|unit| journal.links.units.contains_key(*unit) && !journal.active.contains(*unit))
        .cloned()
        .collect::<BTreeSet<_>>();
    stop(host, &halted)?;
    let (services, infrastructure): (BTreeSet<_>, BTreeSet<_>) = wanted
        .iter()
        .filter(|unit| !halted.contains(*unit))
        .filter(|unit| {
            changes.added.contains(*unit)
                || changes.changed.contains(*unit)
                || touched.contains(*unit)
        })
        .cloned()
        .partition(|unit| is_long_running(&manifest, unit));
    restart(&infrastructure)?;
    restart(&services)
}

fn reset_failed(units: &BTreeSet<String>) {
    if units.is_empty() {
        return;
    }
    let mut arguments = vec!["reset-failed"];
    arguments.extend(units.iter().map(String::as_str));
    let _ = systemctl(&arguments);
}

fn reload_network(linked_now: bool, linked_before: bool) -> Result<()> {
    if linked_now {
        systemctl(&["start", "systemd-networkd.service"])?;
    }
    if linked_now || linked_before {
        command("networkctl", &["reload"])?;
    }
    Ok(())
}

/// Stops and unlinks every unit and fragment of composite `name`, whichever
/// generation it came from, and closes any open change.
pub(crate) fn teardown(layout: &Layout, host: &Lock, name: &str) -> Result<Links> {
    refuse_legacy_links(layout, name)?;
    let links = linked(layout, name)?;
    let mut units = links.units.keys().cloned().collect::<BTreeSet<_>>();
    if let Some(journal) = read_journal(layout, name)? {
        units.extend(journal.links.units.keys().cloned());
    }
    let target = format!("cix-{name}.target");
    host.released(|| {
        let _ = systemctl(&["stop", &target]);
    })?;
    stop(host, &units)?;
    for unit in &units {
        unlink(&layout.units, unit)?;
    }
    for fragment in links.network.keys() {
        unlink(&layout.network, fragment)?;
    }
    systemctl(&["daemon-reload"])?;
    if !links.network.is_empty() {
        let _ = command("networkctl", &["reload"]);
    }
    for generation in links.generations() {
        cleanup_edge_destinations(&generation)?;
        remove_closed_roots(&load_manifest(&generation)?)?;
    }
    clear_journal(layout, name)?;
    Ok(links)
}

/// The generations that links of composite `name` or its open change name:
/// what may still run, and so what prune must keep.
pub(crate) fn in_use(layout: &Layout, name: &str) -> Result<BTreeSet<PathBuf>> {
    let mut generations = linked(layout, name)?.generations();
    if let Some(journal) = read_journal(layout, name)? {
        generations.extend(journal.links.generations());
    }
    Ok(generations)
}

/// Units an older cix linked into `/etc/systemd/system` take precedence over
/// `/run`, so nothing cix links there would take effect.
fn refuse_legacy_links(layout: &Layout, name: &str) -> Result<()> {
    let legacy = scan(layout, &layout.legacy_units, name, "units")?;
    if legacy.is_empty() {
        return Ok(());
    }
    let paths = legacy
        .keys()
        .map(|unit| layout.legacy_units.join(unit).display().to_string())
        .collect::<Vec<_>>()
        .join(" ");
    bail!(
        "composite {name} still has units linked by an older cix in {}, which take precedence over {}; stop them and remove the links, then run this again: systemctl stop {} && rm {paths} && systemctl daemon-reload",
        layout.legacy_units.display(),
        layout.units.display(),
        legacy.keys().cloned().collect::<Vec<_>>().join(" ")
    )
}

/// A generation whose files a power cut emptied is still valid to Nix by
/// name; only its hash tells.
fn verify_generation(generation: &Path) -> Result<()> {
    if !generation.starts_with("/nix/store") {
        return Ok(());
    }
    let path = generation.to_string_lossy();
    crate::host::nix_store(&["--verify-path", &path]).with_context(|| {
        format!(
            "generation {path} is damaged in the Nix store (its contents no longer match their hash, as after a power cut); run nix-store --repair-path {path}, or remove its GC roots under /var/lib/cix-compose and nix-store --delete it, then run cix up again"
        )
    })
}

fn link(
    layout: &Layout,
    directory: &Path,
    name: &str,
    kind: &str,
    file: &str,
    generation: &Path,
) -> Result<()> {
    fs::create_dir_all(directory).with_context(|| format!("creating {}", directory.display()))?;
    let destination = directory.join(file);
    match fs::symlink_metadata(&destination) {
        Ok(metadata) => {
            let owned = metadata.file_type().is_symlink()
                && owned_generation(layout, name, kind, file, &fs::read_link(&destination)?)
                    .is_some();
            if !owned {
                bail!(
                    "refusing to replace {}: it does not belong to composite {name}",
                    destination.display()
                );
            }
        }
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => {
            return Err(error).with_context(|| format!("inspecting {}", destination.display()))
        }
    }
    let source = generation.join(kind).join(file);
    let temporary = directory.join(format!(".{file}.cix-tmp"));
    match fs::remove_file(&temporary) {
        Ok(()) => {}
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => return Err(error).context("removing stale temporary link"),
    }
    symlink(&source, &temporary).with_context(|| format!("linking {}", source.display()))?;
    fs::rename(&temporary, &destination)
        .with_context(|| format!("installing {}", destination.display()))
}

/// Only called for names that [`linked`] or a manifest of this composite gave.
fn unlink(directory: &Path, file: &str) -> Result<()> {
    let path = directory.join(file);
    match fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).with_context(|| format!("unlinking {}", path.display())),
    }
}

/// Creates the groups the generation declares. On a host whose `/etc/group`
/// a NixOS switch rewrites, a group that the switch removed cannot be made
/// again (`/etc/gshadow` still has it), and services that need it fail at
/// their next start, so this refuses with what it found.
fn apply_sysusers(name: &str, generation: &Path) -> Result<()> {
    let fragment = generation
        .join("sysusers.d")
        .join(format!("cix-{name}.conf"));
    let groups = fs::read_to_string(&fragment)
        .unwrap_or_default()
        .lines()
        .filter_map(|line| line.strip_prefix("g "))
        .filter_map(|rest| rest.split_whitespace().next())
        .map(str::to_owned)
        .collect::<Vec<_>>();
    let created = command("systemd-sysusers", &[fragment.to_string_lossy().as_ref()]);
    let present = fs::read_to_string("/etc/group").context("reading /etc/group")?;
    let present = present
        .lines()
        .filter_map(|line| line.split(':').next())
        .collect::<BTreeSet<_>>();
    let missing = groups
        .iter()
        .filter(|group| !present.contains(group.as_str()))
        .cloned()
        .collect::<Vec<_>>();
    if !missing.is_empty() {
        let cause = created
            .err()
            .map(|error| format!(": {}", format!("{error:#}").replace('\n', " ")))
            .unwrap_or_default();
        bail!(
            "composite {name} needs the groups {}, which are missing from this host and could not be created{cause}; on NixOS with users.mutableUsers = false a switch removes them from /etc/group but not from /etc/gshadow",
            missing.join(" ")
        );
    }
    created?;
    if !groups.is_empty() && crate::host::users_are_immutable() {
        eprintln!(
            "warning: this host has users.mutableUsers = false: the next NixOS switch removes the groups {} of composite {name}, and its services then fail at their next start",
            groups.join(" ")
        );
    }
    Ok(())
}

fn prepare_closed_roots(manifest: &Manifest) -> Result<()> {
    if !manifest.closed_root {
        return Ok(());
    }
    for (unit, entry) in &manifest.units {
        if entry.kind == UnitKind::Service {
            prepare_closed_root(&options_for_unit(unit, false)?)?;
        }
    }
    Ok(())
}

fn remove_closed_roots(manifest: &Manifest) -> Result<()> {
    if !manifest.closed_root {
        return Ok(());
    }
    for (unit, entry) in &manifest.units {
        if entry.kind == UnitKind::Service {
            remove_closed_root(&options_for_unit(unit, false)?)?;
        }
    }
    Ok(())
}

pub(crate) fn service_unit_name(composite: &str, path: &str) -> String {
    format!("cix-{composite}-{}.service", unit_path(path))
}

fn stop_order(unit: &str) -> u8 {
    if unit.ends_with(".target") {
        0
    } else if unit.ends_with(".socket") || unit.ends_with(".timer") {
        1
    } else if unit.contains("-edge-") {
        3
    } else if unit.ends_with(".slice") {
        4
    } else {
        2
    }
}

fn cleanup_edge_destinations(generation: &Path) -> Result<()> {
    let compose = Compose::load(&generation.join("compose.json"))?;
    let mut edge_paths = Vec::new();
    collect_edge_paths(&compose.children, &compose.edges, &mut edge_paths);
    let paths = edge_paths
        .into_iter()
        .filter(|path| path.parent() == Some(Path::new("/run")))
        .collect::<BTreeSet<_>>();
    for path in paths {
        match fs::remove_dir(path) {
            Ok(()) => {}
            Err(error)
                if matches!(
                    error.kind(),
                    ErrorKind::NotFound | ErrorKind::DirectoryNotEmpty
                ) => {}
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("removing edge mountpoint {}", path.display()))
            }
        }
    }
    Ok(())
}

fn collect_edge_paths<'a>(
    children: &'a BTreeMap<String, crate::Child>,
    edges: &'a BTreeMap<String, crate::model::Edge>,
    paths: &mut Vec<&'a Path>,
) {
    for edge in edges.values() {
        paths.push(&edge.producer.path);
        paths.extend(
            edge.consumers
                .values()
                .filter_map(|consumer| consumer.path.as_deref()),
        );
    }
    for child in children.values() {
        if let crate::Child::Group(group) = child {
            collect_edge_paths(&group.children, &group.edges, paths);
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::generation::{ManifestService, ManifestUnit};

    use super::*;

    const HASH: &str = "00000000000000000000000000000000";

    fn layout(root: &Path) -> Layout {
        Layout {
            units: root.join("run/systemd/system"),
            legacy_units: root.join("etc/systemd/system"),
            network: root.join("run/systemd/network"),
            store: root.join("store"),
            journals: root.join("run/cix-compose"),
        }
    }

    fn generation(layout: &Layout, hash: &str, name: &str, units: &[(&str, &str)]) -> PathBuf {
        let path = layout
            .store
            .join(format!("{hash}-cix-compose-{name}-generation"));
        fs::create_dir_all(path.join("units")).unwrap();
        let mut manifest_units = BTreeMap::new();
        for (unit, text) in units {
            fs::write(path.join("units").join(unit), text).unwrap();
            manifest_units.insert(
                (*unit).to_owned(),
                ManifestUnit {
                    kind: UnitKind::Service,
                    service: Some("web".into()),
                    scheduled: false,
                },
            );
        }
        let manifest = Manifest {
            name: name.into(),
            units: manifest_units,
            services: BTreeMap::from([(
                "web".into(),
                ManifestService {
                    item_service: "app".into(),
                    store_path: "/nix/store/web".into(),
                    nar_hash: "web".into(),
                    shm: None,
                    directories: Vec::new(),
                },
            )]),
            pods: BTreeMap::new(),
            network_files: BTreeSet::new(),
            closed_root: false,
            degradations: Vec::new(),
        };
        fs::write(
            path.join("manifest.json"),
            serde_json::to_vec(&manifest).unwrap(),
        )
        .unwrap();
        path
    }

    #[test]
    fn a_link_belongs_to_every_generation_of_its_own_composite_only() {
        let root = tempfile::tempdir().unwrap();
        let layout = layout(root.path());
        let one = generation(&layout, HASH, "a", &[("cix-a-web.service", "one")]);
        let two = generation(
            &layout,
            "11111111111111111111111111111111",
            "a",
            &[("cix-a-db.service", "two")],
        );
        let other = generation(&layout, HASH, "a-b", &[("cix-a-b-web.service", "x")]);
        fs::create_dir_all(&layout.units).unwrap();
        symlink(
            one.join("units/cix-a-web.service"),
            layout.units.join("cix-a-web.service"),
        )
        .unwrap();
        symlink(
            two.join("units/cix-a-db.service"),
            layout.units.join("cix-a-db.service"),
        )
        .unwrap();
        symlink(
            other.join("units/cix-a-b-web.service"),
            layout.units.join("cix-a-b-web.service"),
        )
        .unwrap();
        symlink("/etc/elsewhere", layout.units.join("cix-a-foreign.service")).unwrap();
        symlink(
            one.join("units/cix-a-web.service"),
            layout.units.join("cix-a-alias.service"),
        )
        .unwrap();

        let links = linked(&layout, "a").unwrap();
        assert_eq!(
            links.units,
            BTreeMap::from([
                ("cix-a-db.service".to_owned(), two),
                ("cix-a-web.service".to_owned(), one.clone()),
            ])
        );
        assert_eq!(linked(&layout, "a-b").unwrap().units.len(), 1);

        let refused = link(
            &layout,
            &layout.units,
            "a",
            "units",
            "cix-a-foreign.service",
            &one,
        )
        .unwrap_err();
        assert!(refused
            .to_string()
            .contains("does not belong to composite a"));
    }

    #[test]
    fn changes_compare_each_unit_with_the_generation_it_is_linked_into() {
        let root = tempfile::tempdir().unwrap();
        let layout = layout(root.path());
        let one = generation(
            &layout,
            HASH,
            "a",
            &[("cix-a-web.service", "v1"), ("cix-a-old.service", "old")],
        );
        let two = generation(
            &layout,
            "11111111111111111111111111111111",
            "a",
            &[("cix-a-web.service", "v2"), ("cix-a-db.service", "db")],
        );
        let before = Links {
            units: BTreeMap::from([
                ("cix-a-web.service".to_owned(), two.clone()),
                ("cix-a-old.service".to_owned(), one.clone()),
            ]),
            network: BTreeMap::new(),
        };
        let manifest = load_manifest(&two).unwrap();
        let changes = changes(&[&before], &two, &manifest).unwrap();
        assert_eq!(
            changes,
            Changes {
                removed: BTreeSet::from(["cix-a-old.service".to_owned()]),
                changed: BTreeSet::new(),
                added: BTreeSet::from(["cix-a-db.service".to_owned()]),
            }
        );
        let back = Links {
            units: BTreeMap::from([("cix-a-web.service".to_owned(), one.clone())]),
            network: BTreeMap::new(),
        };
        assert_eq!(
            super::changes(&[&before, &back], &two, &manifest)
                .unwrap()
                .changed,
            BTreeSet::from(["cix-a-web.service".to_owned()])
        );
    }

    #[test]
    fn a_new_member_alone_does_not_change_a_shared_unit() {
        let root = tempfile::tempdir().unwrap();
        let layout = layout(root.path());
        let edge = "[Unit]\nPartOf=cix-a.target\nBefore=";
        let one = generation(
            &layout,
            HASH,
            "a",
            &[("cix-a-edge.service", &format!("{edge}cix-a-web.service\n"))],
        );
        let two = generation(
            &layout,
            "11111111111111111111111111111111",
            "a",
            &[(
                "cix-a-edge.service",
                &format!("{edge}cix-a-web.service cix-a-extra.service\n"),
            )],
        );
        let before = Links {
            units: BTreeMap::from([("cix-a-edge.service".to_owned(), one)]),
            network: BTreeMap::new(),
        };
        let manifest = load_manifest(&two).unwrap();
        assert_eq!(
            changes(&[&before], &two, &manifest).unwrap(),
            Changes::default()
        );
    }

    #[test]
    fn an_unfinished_run_leaves_its_journal_as_the_baseline() {
        let root = tempfile::tempdir().unwrap();
        let layout = layout(root.path());
        let one = generation(&layout, HASH, "a", &[("cix-a-web.service", "v1")]);
        let journal = Journal {
            links: Links {
                units: BTreeMap::from([("cix-a-web.service".to_owned(), one)]),
                network: BTreeMap::new(),
            },
            active: BTreeSet::from(["cix-a-web.service".to_owned()]),
        };
        write_journal(&layout, "a", &journal).unwrap();
        let (read, unfinished) = open_change(&layout, "a", &Links::default()).unwrap();
        assert!(unfinished);
        assert_eq!(read.links, journal.links);
        assert_eq!(read.active, journal.active);
        clear_journal(&layout, "a").unwrap();
        assert!(read_journal(&layout, "a").unwrap().is_none());
    }
}
