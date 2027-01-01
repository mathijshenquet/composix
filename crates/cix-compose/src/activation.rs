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
    instances, unit_path,
};

/// A started service counts as up once it has run for one restart delay, and
/// at least this long, without failing or restarting.
const SETTLE_MINIMUM: Duration = Duration::from_secs(1);
const SETTLE_POLL: Duration = Duration::from_millis(250);
pub(crate) const WAIT_NOTICE: Duration = Duration::from_secs(5);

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

/// What may run since the host last matched `active`: every generation a unit
/// may have been started from, and the units that were stopped (inactive,
/// without a job) when the change began. Both only grow until the journal goes.
/// Only a return to `active` (the repair) leaves the stopped units stopped.
#[derive(Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Journal {
    generations: BTreeSet<PathBuf>,
    stopped: BTreeSet<String>,
    /// What to commit when the last handover of this change is done (CIP-116).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pending: Option<Pending>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Pending {
    generation: PathBuf,
    history: Vec<PathBuf>,
}

/// Whether an activation brought every unit up, or left handovers open that the
/// `READY` hooks complete.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Outcome {
    Done,
    HandingOver(BTreeSet<String>),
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

/// The generation that the open change of `name` waits for its handovers to reach.
pub(crate) fn pending(layout: &Layout, name: &str) -> Result<Option<PathBuf>> {
    Ok(read_journal(layout, name)?
        .and_then(|journal| journal.pending)
        .map(|pending| pending.generation))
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

/// Opens the change of composite `name`, or extends the one an earlier run
/// left, with the links found now and `goal`, before any link moves.
fn open_change(layout: &Layout, name: &str, goal: &Path) -> Result<Journal> {
    let now = linked(layout, name)?;
    let units = now.units.keys().cloned().collect::<BTreeSet<_>>();
    let mut journal = match read_journal(layout, name)? {
        Some(journal) => {
            eprintln!(
                "warning: an earlier cix run on {name} did not finish; repairing what it left behind"
            );
            cancel_stale_jobs(&units)?;
            journal
        }
        None => Journal {
            generations: BTreeSet::new(),
            stopped: stopped(&units)?,
            pending: None,
        },
    };
    journal.generations.extend(now.generations());
    journal.generations.extend(instances::generations(name)?);
    journal.generations.insert(goal.to_path_buf());
    write_journal(layout, name, &journal)?;
    Ok(journal)
}

/// Units that are inactive and have no job: what an operator stopped, or what
/// finished.
fn stopped(units: &BTreeSet<String>) -> Result<BTreeSet<String>> {
    let pending = jobs_of(units)?
        .into_iter()
        .map(|(_, unit)| unit)
        .collect::<BTreeSet<_>>();
    Ok(active_states(units)?
        .into_iter()
        .filter(|(unit, state)| state == "inactive" && !pending.contains(unit))
        .map(|(unit, _)| unit)
        .collect())
}

fn active_states(units: &BTreeSet<String>) -> Result<BTreeMap<String, String>> {
    let names = units.iter().map(String::as_str).collect::<Vec<_>>();
    Ok(unit_properties(&names, &["ActiveState"])?
        .into_iter()
        .zip(units)
        .map(|(mut properties, unit)| {
            (
                unit.clone(),
                properties.remove("ActiveState").unwrap_or_default(),
            )
        })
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
pub(crate) fn unit_text(generation: &Path, unit: &str) -> Result<Vec<String>> {
    let path = generation.join("units").join(unit);
    Ok(fs::read_to_string(&path)
        .with_context(|| format!("reading {}", path.display()))?
        .lines()
        .filter(|line| !line.starts_with("Before="))
        .map(str::to_owned)
        .collect())
}

/// Units of `goal` whose text differs between any two generations that may
/// have run them.
fn differing(
    generations: &BTreeSet<PathBuf>,
    goal: &Path,
    manifest: &Manifest,
) -> Result<BTreeSet<String>> {
    let mut differing = BTreeSet::new();
    for unit in manifest.units.keys() {
        let wanted = unit_text(goal, unit)?;
        for generation in generations {
            if generation.join("units").join(unit).exists()
                && unit_text(generation, unit)? != wanted
            {
                differing.insert(unit.clone());
                break;
            }
        }
    }
    Ok(differing)
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Mode {
    /// `up` and `rollback`: wait until the units are up, and on a failure
    /// return to `active`.
    Transaction,
    /// `activate`: the goal is `active` itself. With nothing to repair, as
    /// after a boot, start jobs are queued without waiting, so that a service
    /// that takes long to get ready holds neither the host lock nor the boot.
    Activate,
}

/// Brings composite `name` to generation `goal`, restarting also the services
/// in `rotated`, then runs `prepare` and commits `goal` with `history` as the
/// history of active generations. A service with `handover` whose instance
/// changed gets a candidate instead: then the commit waits in the journal for
/// the last `READY` (CIP-116). On a failure it returns to `active`. The
/// journal goes only once the host is at `active`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn transition(
    layout: &Layout,
    host: &Lock,
    name: &str,
    goal: &Path,
    rotated: &BTreeSet<String>,
    mode: Mode,
    history: &[PathBuf],
    prepare: impl FnOnce() -> Result<()>,
) -> Result<Outcome> {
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
    instances::refuse_overlap(name)?;
    // Without a candidate no READY can change a record any more, so a handover that
    // finished while this run waited for the lock is committed before it builds on it.
    // An activation goes on without that: it returns to active, and commits nothing.
    if let Err(error) = complete(layout, name) {
        if mode == Mode::Transaction {
            return Err(error);
        }
        eprintln!("warning: could not tell whether {name} completed a handover: {error:#}");
    }
    if mode == Mode::Activate
        && read_journal(layout, name)?.is_none()
        && linked(layout, name)?
            .generations()
            .iter()
            .all(|generation| generation == goal)
    {
        let clean = Journal {
            generations: BTreeSet::from([goal.to_path_buf()]),
            ..Journal::default()
        };
        converge(layout, host, name, goal, &clean, rotated, false)?;
        return Ok(Outcome::Done);
    }
    if mode == Mode::Transaction {
        refuse_restarts_under_instances(layout, name, goal, &manifest, rotated)?;
    }
    let mut journal = open_change(layout, name, goal)?;
    if mode == Mode::Activate {
        // The goal is active, so this is the repair.
        repair(layout, host, name, &mut journal).context(
            "activation failed; run cix up or cix rollback to repair what it left behind",
        )?;
        clear_journal(layout, name)?;
        return Ok(Outcome::Done);
    }
    // What was stopped counts only on the way back to active: an up or a
    // rollback starts every unit of its goal.
    let forward = Journal {
        generations: journal.generations.clone(),
        ..Journal::default()
    };
    let result =
        converge(layout, host, name, goal, &forward, rotated, true).and_then(|handovers| {
            prepare()?;
            if handovers.is_empty() {
                // A record names the goal only once it is active: a commit that fails
                // returns to active, and the record must still name what runs there.
                crate::host::commit_active(name, goal, history)?;
                instances::advance(name, goal, &manifest)?;
                clear_journal(layout, name)?;
                return Ok(Outcome::Done);
            }
            journal.pending = Some(Pending {
                generation: goal.to_path_buf(),
                history: history.to_vec(),
            });
            write_journal(layout, name, &journal)?;
            instances::advance(name, goal, &manifest)?;
            let candidates = instances::begin(name, goal, &handovers)?;
            link_instances(layout, name, &candidates)?;
            systemctl(&["daemon-reload"])?;
            let units = candidates.keys().cloned().collect::<BTreeSet<_>>();
            reset_failed(&units)?;
            host.released(|| start(&units))??;
            Ok(Outcome::HandingOver(handovers))
        });
    let error = match result {
        Ok(outcome) => return Ok(outcome),
        Err(error) => error,
    };
    match abort_handovers(host, name).and_then(|()| repair(layout, host, name, &mut journal)) {
        Ok(active) => {
            clear_journal(layout, name)?;
            Err(error.context(match active {
                None => "activation failed; removed what it had linked".to_owned(),
                Some(active) => format!(
                    "activation failed; returned to the active generation {}",
                    active.display()
                ),
            }))
        }
        Err(repair_error) => Err(error.context(format!(
            "activation failed, and returning to the active generation failed too: {repair_error:#}; run cix up or cix rollback again to repair"
        ))),
    }
}

/// CIP-116 §3.4 before anything stops: the restarts that the forward converge of an up
/// or a rollback to `goal` would make, against what the running instances need.
fn refuse_restarts_under_instances(
    layout: &Layout,
    name: &str,
    goal: &Path,
    manifest: &Manifest,
    rotated: &BTreeSet<String>,
) -> Result<()> {
    // A record that cannot be read fails an up before anything changes.
    instances::records(name)?;
    let mut generations = read_journal(layout, name)?
        .map(|journal| journal.generations)
        .unwrap_or_default();
    generations.extend(linked(layout, name)?.generations());
    generations.extend(instances::generations(name)?);
    generations.insert(goal.to_path_buf());
    let differing = differing(&generations, goal, manifest)?;
    let (infrastructure, _) = restart_plan(name, manifest, &differing, rotated);
    instances::refuse_restarts_under(&instances::needs(name, manifest)?, &infrastructure)
}

/// Stops every candidate of `name`. It stops being one first, under its
/// service's lock, so that a `READY` after that makes it nothing: a race with
/// `READY` never stops the target.
pub(crate) fn abort_handovers(host: &Lock, name: &str) -> Result<()> {
    let candidates = instances::withdraw(name)?;
    stop(host, &candidates.into_keys().collect())
}

/// Returns an open handover of `name` to `active`: stops the candidates, and
/// repairs what the change left. `None` when no handover was open; else `active`, and
/// the generations the handover was heading for.
pub(crate) fn abort(
    layout: &Layout,
    host: &Lock,
    name: &str,
) -> Result<Option<(PathBuf, BTreeSet<PathBuf>)>> {
    let candidates = instances::withdraw(name)?;
    if candidates.is_empty() {
        return Ok(None);
    }
    stop(host, &candidates.keys().cloned().collect())?;
    let active = return_to_active(layout, host, name)?;
    Ok(Some((active, candidates.into_values().collect())))
}

/// Repairs composite `name` back to `active`, as after a failed activation.
pub(crate) fn return_to_active(layout: &Layout, host: &Lock, name: &str) -> Result<PathBuf> {
    abort_handovers(host, name)?;
    let active =
        crate::host::active_generation(name)?.context("a handover needs an active generation")?;
    let mut journal = open_change(layout, name, &active)?;
    repair(layout, host, name, &mut journal)?;
    clear_journal(layout, name)?;
    Ok(active)
}

/// `cix rollback --stop-first` before its transition to `goal`.
pub(crate) fn stop_first(host: &Lock, name: &str, goal: &Path) -> Result<()> {
    let units = instances::stop_first(name, goal)?;
    stop(host, &units)
}

/// Stops each instance of `name` that handed over and still runs, with its own stop
/// signal and timeout, so that a rollback can start it afresh (CIP-117 §3.1). Never a
/// target.
pub(crate) fn stop_leaving(host: &Lock, name: &str) -> Result<()> {
    let leaving = instances::leaving(name)?;
    stop(host, &leaving)?;
    let still = instances::leaving(name)?;
    if !still.is_empty() {
        bail!(
            "{} still run after their stop",
            still.into_iter().collect::<Vec<_>>().join(" ")
        );
    }
    Ok(())
}

/// Rule 1 of CIP-116: when no service of `name` has a candidate left and
/// every target runs the generation the open change waits for (and said
/// `READY` in its current run), that generation becomes active. Without an
/// open change, as after a reboot, the records alone decide. Needs the
/// composite's and the host's locks; commands run it before they read
/// `active` or its history.
pub(crate) fn complete(layout: &Layout, name: &str) -> Result<()> {
    let Some((generation, history)) = completed(layout, name)? else {
        return Ok(());
    };
    if crate::host::active_generation(name)?.as_deref() != Some(generation.as_path()) {
        crate::host::commit_active(name, &generation, &history)?;
    }
    if read_journal(layout, name)?.is_some_and(|journal| journal.pending.is_some()) {
        clear_journal(layout, name)?;
    }
    Ok(())
}

fn completed(layout: &Layout, name: &str) -> Result<Option<(PathBuf, Vec<PathBuf>)>> {
    let records = instances::records(name)?;
    if records.is_empty() || records.values().any(|place| place.candidate.is_some()) {
        return Ok(None);
    }
    let targets = records
        .values()
        .map(|place| place.generation[&place.target].clone())
        .collect::<BTreeSet<_>>();
    let pending = read_journal(layout, name)?.and_then(|journal| journal.pending);
    let active = crate::host::active_generation(name)?;
    match pending {
        Some(pending) => {
            let ready = records.iter().try_fold(true, |ready, (service, place)| {
                Ok::<_, anyhow::Error>(
                    ready
                        && instances::runs(name, service)?
                            .get(&place.target)
                            .is_some_and(|run| run.ready),
                )
            })?;
            Ok(
                (targets == BTreeSet::from([pending.generation.clone()]) && ready)
                    .then_some((pending.generation, pending.history)),
            )
        }
        None => {
            if targets.len() != 1 {
                return Ok(None);
            }
            let generation = targets.into_iter().next().expect("one target generation");
            if active.as_ref() == Some(&generation) || active.is_none() {
                return Ok(None);
            }
            let mut history = crate::host::history(name)?;
            history.push(generation.clone());
            Ok(Some((generation, history)))
        }
    }
}

/// Completes a handover whose last `READY` came while someone held the
/// composite's lock: every holder runs this after it lets go, and so do the
/// hooks. Whoever holds the lock when a record changes thus sees the change
/// after it lets go, or a later holder does.
pub(crate) fn complete_after_release(name: &str) {
    let layout = Layout::system();
    match completed(&layout, name) {
        Ok(Some(_)) => {}
        Ok(None) => return,
        Err(error) => {
            eprintln!("warning: could not tell whether {name} completed a handover: {error:#}");
            return;
        }
    }
    let Ok(Some(lock)) = Lock::try_composite(name) else {
        return;
    };
    if let Err(error) = Lock::host().and_then(|_host| complete(&layout, name)) {
        eprintln!("warning: could not complete the handover of {name}: {error:#}");
    }
    drop(lock);
}

/// Returns composite `name` to `active`, or with nothing active removes it.
fn repair(
    layout: &Layout,
    host: &Lock,
    name: &str,
    journal: &mut Journal,
) -> Result<Option<PathBuf>> {
    let Some(active) = crate::host::active_generation(name)? else {
        remove_all(layout, host, name, journal)?;
        return Ok(None);
    };
    journal
        .generations
        .extend(linked(layout, name)?.generations());
    journal.generations.insert(active.clone());
    write_journal(layout, name, journal)?;
    converge(layout, host, name, &active, journal, &BTreeSet::new(), true)?;
    // A commit can fail after active moved: the records then still name what ran before.
    instances::advance(name, &active, &load_manifest(&active)?)?;
    Ok(Some(active))
}

/// Links generation `goal`, restarts every unit of it whose text differs
/// between any two generations of the journal and the services in `rotated`,
/// starts the others except those that were stopped, and with `wait` checks
/// that they are up. Holds the host lock while links change, and lets go of
/// it while units stop or start.
///
/// Instances follow their records instead (CIP-116): converge restarts and
/// stops none of them, and starts only the targets. It returns the services
/// whose instance in `goal` differs from their target's: an up hands those
/// over; on the way back to `active` they keep what their record names.
fn converge(
    layout: &Layout,
    host: &Lock,
    name: &str,
    goal: &Path,
    journal: &Journal,
    rotated: &BTreeSet<String>,
    wait: bool,
) -> Result<BTreeSet<String>> {
    let manifest = load_manifest(goal)?;
    apply_sysusers(name, goal)?;
    prepare_closed_roots(&manifest)?;
    let now = linked(layout, name)?;
    let plan = instances::plan(name, goal, &manifest)?;
    let mut foreign = now.units.keys().cloned().collect::<BTreeSet<_>>();
    for generation in journal
        .generations
        .iter()
        .filter(|generation| *generation != goal)
    {
        foreign.extend(load_manifest(generation)?.units.into_keys());
    }
    // A unit file that is not ours stays, and so does its unit: the journal
    // only says that a unit of that name may have run from our generation.
    foreign
        .retain(|unit| !manifest.units.contains_key(unit) && !held_by_another(layout, name, unit));
    stop(host, &foreign)?;
    for unit in &foreign {
        unlink(&layout.units, unit)?;
    }
    for unit in manifest.units.keys() {
        if manifest.units[unit].kind != UnitKind::Instance {
            link(layout, &layout.units, name, "units", unit, goal)?;
        }
    }
    link_instances(layout, name, &plan.links)?;
    for fragment in now.network.keys() {
        if !manifest.network_files.contains(fragment) {
            unlink(&layout.network, fragment)?;
        }
    }
    for fragment in &manifest.network_files {
        link(layout, &layout.network, name, "network", fragment, goal)?;
    }
    systemctl(&["daemon-reload"])?;
    reset_failed(&foreign)?;
    reload_network(!manifest.network_files.is_empty(), !now.network.is_empty())?;

    let wanted = manifest
        .units
        .keys()
        .filter(|unit| is_started_by_target(&manifest, unit))
        .cloned()
        .collect::<BTreeSet<_>>();
    let halted = journal
        .stopped
        .intersection(&wanted)
        .cloned()
        .collect::<BTreeSet<_>>();
    let differing = differing(&journal.generations, goal, &manifest)?;
    let (mut infrastructure, mut services) = restart_plan(name, &manifest, &differing, rotated);
    infrastructure.retain(|unit| !halted.contains(unit));
    services.retain(|unit| !halted.contains(unit));
    // An up or a rollback was refused before it began (refuse_restarts_under_instances);
    // this guards a repair, which returns to what ran before.
    instances::refuse_restarts_under(&instances::needs(name, &manifest)?, &infrastructure)?;
    let halted = halted
        .into_iter()
        .chain(journal.stopped.intersection(&plan.targets).cloned())
        .collect::<BTreeSet<_>>();
    let starting = wanted
        .iter()
        .chain(&plan.targets)
        .filter(|unit| {
            !halted.contains(*unit) && !infrastructure.contains(*unit) && !services.contains(*unit)
        })
        .cloned()
        .collect::<BTreeSet<_>>();
    let mut long = long_running(&manifest);
    long.extend(plan.targets.iter().cloned());
    let before = unit_properties(
        &as_strs(&long),
        &["ActiveState", "ExecMainStartTimestampMonotonic"],
    )?;
    let started = long
        .iter()
        .zip(&before)
        .filter(|(unit, properties)| {
            !halted.contains(*unit)
                && (services.contains(*unit)
                    || properties.get("ActiveState").map(String::as_str) != Some("active"))
        })
        .map(|(unit, properties)| {
            let since = properties
                .get("ExecMainStartTimestampMonotonic")
                .cloned()
                .unwrap_or_default();
            (unit.clone(), since)
        })
        .collect::<BTreeMap<_, _>>();
    let target = format!("cix-{name}.target");
    stop(host, &halted)?;
    // A deliberate activation must not hit the start limit that guards
    // automatic restarts, as a few quick rollbacks would. Best effort:
    // systemd refuses units it has not loaded yet, which have no count.
    let mut limited = vec!["reset-failed"];
    limited.extend(
        infrastructure
            .iter()
            .chain(&services)
            .chain(&starting)
            .map(String::as_str),
    );
    if limited.len() > 1 {
        let _ = systemctl(&limited);
    }
    // Jobs are queued without waiting, so that a unit a killed run left
    // activating cannot hold up the restart that replaces it. The target is
    // started without its wants, which would start stopped units again.
    host.released(|| -> Result<()> {
        restart(&infrastructure)?;
        restart(&services)?;
        start(&starting)?;
        systemctl(&[
            "start",
            "--no-block",
            "--job-mode=ignore-dependencies",
            &target,
        ])?;
        if !wait {
            return Ok(());
        }
        wait_for_jobs(&manifest)?;
        let failed = settle_failures(&manifest, &started, &halted)?;
        if !failed.is_empty() {
            bail!(
                "these units are not up after activation: {}",
                failed.into_iter().collect::<Vec<_>>().join(" ")
            );
        }
        Ok(())
    })??;
    if !plan.unreadable.is_empty() {
        bail!(
            "the instances of {} did not start, and the rest did: {}",
            plan.unreadable
                .keys()
                .cloned()
                .collect::<Vec<_>>()
                .join(", "),
            plan.unreadable
                .values()
                .map(|error| format!("{error:#}"))
                .collect::<Vec<_>>()
                .join("; ")
        );
    }
    Ok(plan.handovers)
}

fn link_instances(layout: &Layout, name: &str, links: &BTreeMap<String, PathBuf>) -> Result<()> {
    for (unit, generation) in links {
        link(layout, &layout.units, name, "units", unit, generation)?;
        instances::create_env_file(&generation.join("units").join(unit))?;
    }
    Ok(())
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
            UnitKind::Slice | UnitKind::Target | UnitKind::Instance => false,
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

fn start(units: &BTreeSet<String>) -> Result<()> {
    if units.is_empty() {
        return Ok(());
    }
    let mut arguments = vec!["start", "--no-block"];
    arguments.extend(units.iter().map(String::as_str));
    systemctl(&arguments)
}

/// Stops those of `units` that are not inactive, without holding the host
/// lock: a long stop timeout must not hold up other composites. A stop that
/// fails fails the run, so that the repair stops the unit again.
fn stop(host: &Lock, units: &BTreeSet<String>) -> Result<()> {
    let mut running = active_states(units)?
        .into_iter()
        .filter(|(_, state)| state != "inactive")
        .map(|(unit, _)| unit)
        .collect::<Vec<_>>();
    if running.is_empty() {
        return Ok(());
    }
    running.sort_by_key(|unit| stop_order(unit));
    let mut arguments = vec!["stop"];
    arguments.extend(running.iter().map(String::as_str));
    host.released(|| systemctl(&arguments))?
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
                    services.extend(
                        pod.members
                            .iter()
                            .filter(|member| manifest.units.contains_key(*member))
                            .cloned(),
                    );
                }
            }
            UnitKind::Service if !entry.scheduled => {
                services.insert(unit.clone());
            }
            UnitKind::Service | UnitKind::Slice | UnitKind::Target | UnitKind::Instance => {}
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
/// start job ends when the probe passed. Each unit's own start timeout bounds
/// that, except for an instance, which has none so that a candidate may warm
/// up as long as it needs: the wait for one ends after its handover's `within`.
fn wait_for_jobs(manifest: &Manifest) -> Result<()> {
    let units = manifest.units.keys().cloned().collect::<BTreeSet<_>>();
    let mut within = BTreeMap::new();
    for (unit, entry) in &manifest.units {
        let handover = entry
            .service
            .as_ref()
            .and_then(|service| manifest.services.get(service)?.handover.as_ref());
        if let (UnitKind::Instance, Some(handover)) = (entry.kind, handover) {
            within.insert(unit, cix_manifest::parse_duration(&handover.within)?);
        }
    }
    let started = Instant::now();
    let mut announced = false;
    loop {
        let jobs = jobs_of(&units)?;
        if jobs.is_empty() {
            return Ok(());
        }
        if let Some((unit, limit)) = jobs.iter().find_map(|(_, unit)| {
            within
                .get(unit)
                .filter(|limit| started.elapsed() > **limit)
                .map(|limit| (unit, limit))
        }) {
            bail!(
                "{unit} did not say READY within {}, the within of its handover",
                cix_manifest::format_duration(*limit)
            );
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

/// Units that are not up. Any unit the target starts, except those in
/// `halted`, must not be failed. A
/// service in `started` (mapped to its main-process start time before) must
/// run for one restart delay, at least [`SETTLE_MINIMUM`], without a restart,
/// and be active at the end, unless it ran and exited with status 0.
fn settle_failures(
    manifest: &Manifest,
    started: &BTreeMap<String, String>,
    halted: &BTreeSet<String>,
) -> Result<BTreeSet<String>> {
    let units = manifest
        .units
        .keys()
        .filter(|unit| {
            (is_started_by_target(manifest, unit) || started.contains_key(*unit))
                && !halted.contains(*unit)
        })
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
fn cancel_stale_jobs(units: &BTreeSet<String>) -> Result<()> {
    let jobs = jobs_of(units)?;
    if jobs.is_empty() {
        return Ok(());
    }
    let mut arguments = vec!["cancel"];
    arguments.extend(jobs.iter().map(|(id, _)| id.as_str()));
    let _ = systemctl(&arguments);
    Ok(())
}

/// Stops and unlinks every unit and fragment of composite `name`, whichever
/// generation it came from.
fn remove_all(layout: &Layout, host: &Lock, name: &str, journal: &Journal) -> Result<Links> {
    let links = linked(layout, name)?;
    let mut generations = journal.generations.clone();
    generations.extend(links.generations());
    let mut units = links.units.keys().cloned().collect::<BTreeSet<_>>();
    let mut manifests = Vec::new();
    for generation in &generations {
        let manifest = load_manifest(generation)?;
        units.extend(manifest.units.keys().cloned());
        manifests.push(manifest);
    }
    units.retain(|unit| !held_by_another(layout, name, unit));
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
    reset_failed(&units)?;
    reload_network(false, !links.network.is_empty())?;
    for manifest in &manifests {
        remove_closed_roots(manifest)?;
    }
    Ok(links)
}

fn reset_failed(units: &BTreeSet<String>) -> Result<()> {
    let failed = active_states(units)?
        .into_iter()
        .filter(|(_, state)| state == "failed")
        .map(|(unit, _)| unit)
        .collect::<Vec<_>>();
    if failed.is_empty() {
        return Ok(());
    }
    let mut arguments = vec!["reset-failed"];
    arguments.extend(failed.iter().map(String::as_str));
    systemctl(&arguments)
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
    let journal = read_journal(layout, name)?.unwrap_or_default();
    let links = remove_all(layout, host, name, &journal)?;
    instances::forget(name)?;
    clear_journal(layout, name)?;
    Ok(links)
}

/// The generations that links of composite `name` or its open change name:
/// what may still run, and so what prune must keep.
pub(crate) fn in_use(layout: &Layout, name: &str) -> Result<BTreeSet<PathBuf>> {
    let mut generations = linked(layout, name)?.generations();
    if let Some(journal) = read_journal(layout, name)? {
        generations.extend(journal.generations);
    }
    generations.extend(instances::generations(name)?);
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

fn held_by_another(layout: &Layout, name: &str, unit: &str) -> bool {
    let path = layout.units.join(unit);
    match fs::read_link(&path) {
        Ok(target) => owned_generation(layout, name, "units", unit, &target).is_none(),
        Err(error) => error.kind() != ErrorKind::NotFound,
    }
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
        // Preparing a root changes nothing that its running instance sees.
        if matches!(entry.kind, UnitKind::Service | UnitKind::Instance) {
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
        if matches!(entry.kind, UnitKind::Service | UnitKind::Instance) {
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
                    handover: None,
                    claims: None,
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
        assert!(held_by_another(&layout, "a", "cix-a-foreign.service"));
        assert!(held_by_another(&layout, "a", "cix-a-b-web.service"));
        assert!(!held_by_another(&layout, "a", "cix-a-web.service"));
        assert!(!held_by_another(&layout, "a", "cix-a-gone.service"));
    }

    #[test]
    fn a_unit_differs_when_any_generation_that_may_run_it_differs() {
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
        let three = generation(
            &layout,
            "22222222222222222222222222222222",
            "a",
            &[("cix-a-web.service", "v2"), ("cix-a-db.service", "db")],
        );
        let manifest = load_manifest(&three).unwrap();
        let only_two = BTreeSet::from([two.clone()]);
        assert_eq!(
            differing(&only_two, &three, &manifest).unwrap(),
            BTreeSet::new()
        );
        let both = BTreeSet::from([one, two]);
        assert_eq!(
            differing(&both, &three, &manifest).unwrap(),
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
        let manifest = load_manifest(&two).unwrap();
        assert_eq!(
            differing(&BTreeSet::from([one]), &two, &manifest).unwrap(),
            BTreeSet::new()
        );
    }

    #[test]
    fn an_unfinished_run_extends_its_journal_and_keeps_what_was_stopped() {
        let root = tempfile::tempdir().unwrap();
        let layout = layout(root.path());
        let one = generation(&layout, HASH, "a", &[("cix-a-web.service", "v1")]);
        let two = generation(
            &layout,
            "11111111111111111111111111111111",
            "a",
            &[("cix-a-web.service", "v2")],
        );
        let journal = Journal {
            generations: BTreeSet::from([one.clone()]),
            stopped: BTreeSet::from(["cix-a-web.service".to_owned()]),
            pending: None,
        };
        write_journal(&layout, "a", &journal).unwrap();
        let extended = open_change(&layout, "a", &two).unwrap();
        assert_eq!(extended.generations, BTreeSet::from([one, two]));
        assert_eq!(extended.stopped, journal.stopped);
        assert_eq!(read_journal(&layout, "a").unwrap(), Some(extended));
        clear_journal(&layout, "a").unwrap();
        assert!(read_journal(&layout, "a").unwrap().is_none());
    }
}
