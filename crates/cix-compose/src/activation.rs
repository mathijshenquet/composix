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
    host::{
        command, jobs_of, parse_time_span, systemctl, systemctl_is_active, unit_properties, Lock,
    },
    unit_path, Compose,
};

/// A started service counts as up once it has run for one restart delay, and
/// at least this long, without failing or restarting.
const SETTLE_MINIMUM: Duration = Duration::from_secs(1);
const SETTLE_POLL: Duration = Duration::from_millis(250);
const WAIT_NOTICE: Duration = Duration::from_secs(5);

pub(crate) struct Layout {
    pub(crate) units: PathBuf,
    pub(crate) network: PathBuf,
    pub(crate) store: PathBuf,
    pub(crate) journals: PathBuf,
}

impl Layout {
    pub(crate) fn system() -> Self {
        Self {
            units: "/run/systemd/system".into(),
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

/// The state a transition starts from: an unfinished run's journal if there is
/// one, since its links may be half moved and not yet loaded, else the links.
fn baseline(layout: &Layout, name: &str) -> Result<(Journal, bool)> {
    if let Some(journal) = read_journal(layout, name)? {
        eprintln!(
            "warning: an earlier cix run on {name} did not finish; comparing with the units linked before it"
        );
        return Ok((journal, true));
    }
    let links = linked(layout, name)?;
    let units = links.units.keys().map(String::as_str).collect::<Vec<_>>();
    let active = unit_properties(&units, &["ActiveState"])?
        .into_iter()
        .zip(&units)
        .filter(|(properties, _)| {
            properties.get("ActiveState").map(String::as_str) == Some("active")
        })
        .map(|(_, unit)| (*unit).to_owned())
        .collect();
    Ok((Journal { links, active }, false))
}

pub(crate) fn load_manifest(generation: &Path) -> Result<Manifest> {
    let path = generation.join("manifest.json");
    let contents = fs::read(&path).with_context(|| format!("reading {}", path.display()))?;
    serde_json::from_slice(&contents).with_context(|| format!("parsing {}", path.display()))
}

#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Changes {
    pub(crate) removed: BTreeSet<String>,
    pub(crate) changed: BTreeSet<String>,
    pub(crate) added: BTreeSet<String>,
}

/// Compares the unit files of `new` with those of `before` and of `now`, unit
/// by unit. The two differ only after a run that was killed halfway: then a
/// unit counts as changed when either differs, since either may be loaded.
pub(crate) fn changes(
    before: &Links,
    now: &Links,
    new: &Path,
    new_manifest: &Manifest,
) -> Result<Changes> {
    let mut changes = Changes::default();
    for unit in before.units.keys().chain(now.units.keys()) {
        if !new_manifest.units.contains_key(unit) {
            changes.removed.insert(unit.clone());
        }
    }
    for unit in new_manifest.units.keys() {
        let wanted = fs::read(new.join("units").join(unit))?;
        let mut differs = false;
        for generation in [before.units.get(unit), now.units.get(unit)]
            .into_iter()
            .flatten()
        {
            differs |= fs::read(generation.join("units").join(unit))? != wanted;
        }
        if differs {
            changes.changed.insert(unit.clone());
        } else if !before.units.contains_key(unit) {
            changes.added.insert(unit.clone());
        }
    }
    Ok(changes)
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Mode {
    /// `up` and `rollback`: wait until the units are up, and on a failure put
    /// the links found before back.
    Transaction,
    /// `activate`: `active` is the desired state, so it stays linked; start jobs
    /// are queued without waiting, so that a service that takes long to get
    /// ready holds neither the host lock nor the boot.
    Activate,
}

#[derive(Default)]
struct Progress {
    touched: BTreeSet<String>,
    loaded: bool,
}

/// Links, loads and starts generation `new` of composite `name`, restarting
/// what changed and the services in `rotated`, then runs `commit`. In a
/// [`Mode::Transaction`] a failure in either returns to the links found before.
pub(crate) fn transition(
    layout: &Layout,
    host: &Lock,
    name: &str,
    new: &Path,
    rotated: &BTreeSet<String>,
    mode: Mode,
    commit: impl FnOnce() -> Result<()>,
) -> Result<()> {
    let manifest = load_manifest(new)?;
    if manifest.name != name {
        bail!(
            "generation {} belongs to composite {:?}, expected {name:?}",
            new.display(),
            manifest.name
        );
    }
    let (before, unfinished) = baseline(layout, name)?;
    write_journal(layout, name, &before)?;
    let mut progress = Progress::default();
    let plan = Plan {
        name,
        new,
        manifest: &manifest,
        before: &before,
        rotated,
        mode,
        unfinished,
    };
    let result = forward(layout, host, &plan, &mut progress).and_then(|()| commit());
    let Err(error) = result else {
        return clear_journal(layout, name);
    };
    if mode == Mode::Activate {
        if progress.loaded {
            clear_journal(layout, name)?;
        }
        return Err(error);
    }
    match restore(layout, name, &before, new, &manifest, &progress.touched) {
        Ok(()) => {
            clear_journal(layout, name)?;
            Err(error.context(if before.links.is_empty() {
                "activation failed; removed what it had linked"
            } else {
                "activation failed; returned to the units that ran before"
            }))
        }
        Err(restore_error) => Err(error.context(format!(
            "activation failed, and returning to the units that ran before failed too: {restore_error:#}; run cix up or cix rollback again to repair"
        ))),
    }
}

struct Plan<'a> {
    name: &'a str,
    new: &'a Path,
    manifest: &'a Manifest,
    before: &'a Journal,
    rotated: &'a BTreeSet<String>,
    mode: Mode,
    unfinished: bool,
}

/// Holds the host lock while links change, and lets go of it while it waits
/// for the units to start.
fn forward(layout: &Layout, host: &Lock, plan: &Plan, progress: &mut Progress) -> Result<()> {
    let Plan {
        name,
        new,
        manifest,
        before,
        rotated,
        mode,
        unfinished,
    } = *plan;
    let touched = &mut progress.touched;
    let now = linked(layout, name)?;
    if unfinished {
        cancel_stale_jobs(&before.links, &now)?;
    }
    let changes = changes(&before.links, &now, new, manifest)?;
    apply_sysusers(name, new)?;
    prepare_closed_roots(manifest)?;
    let target = format!("cix-{name}.target");
    let was_active = systemctl_is_active(&target)?;

    for unit in &changes.removed {
        touched.insert(unit.clone());
        let _ = systemctl(&["stop", unit]);
        unlink(&layout.units, unit)?;
    }
    let removed_from = changes
        .removed
        .iter()
        .flat_map(|unit| [before.links.units.get(unit), now.units.get(unit)])
        .flatten()
        .cloned()
        .collect::<BTreeSet<_>>();
    for generation in removed_from {
        cleanup_edge_destinations(&generation)?;
    }
    for unit in manifest.units.keys() {
        link(layout, &layout.units, name, "units", unit, new)?;
    }
    for fragment in before.links.network.keys().chain(now.network.keys()) {
        if !manifest.network_files.contains(fragment) {
            unlink(&layout.network, fragment)?;
        }
    }
    for fragment in &manifest.network_files {
        link(layout, &layout.network, name, "network", fragment, new)?;
    }
    touched.extend(changes.added.iter().cloned());
    systemctl(&["daemon-reload"])?;
    progress.loaded = true;
    reload_network(
        !manifest.network_files.is_empty(),
        !before.links.network.is_empty() || !now.network.is_empty(),
    )?;
    // Jobs are queued without waiting, so that a unit a killed run left
    // activating cannot hold up the restart that replaces it; a transaction
    // then waits for the queue below.
    let waited = host.released(|| -> Result<()> {
        systemctl(&["start", "--no-block", &target])?;
        let mut started = changes
            .added
            .iter()
            .filter(|unit| is_long_running(manifest, unit))
            .cloned()
            .collect::<BTreeSet<_>>();
        if !was_active {
            started.extend(
                manifest
                    .units
                    .keys()
                    .filter(|unit| is_long_running(manifest, unit))
                    .cloned(),
            );
        }
        if was_active {
            let (infrastructure, services) =
                restart_plan(name, manifest, &changes.changed, rotated);
            touched.extend(infrastructure.iter().cloned());
            touched.extend(services.iter().cloned());
            restart(&infrastructure)?;
            restart(&services)?;
            started.extend(services);
        }
        if mode == Mode::Activate {
            return Ok(());
        }
        wait_for_jobs(manifest)?;
        let failed = settle_failures(manifest, &started)?;
        if !failed.is_empty() {
            bail!(
                "these units failed during activation: {}",
                failed.into_iter().collect::<Vec<_>>().join(" ")
            );
        }
        Ok(())
    })?;
    waited
}

fn is_long_running(manifest: &Manifest, unit: &str) -> bool {
    manifest
        .units
        .get(unit)
        .is_some_and(|entry| entry.kind == UnitKind::Service && !entry.scheduled)
}

fn restart(units: &BTreeSet<String>) -> Result<()> {
    if units.is_empty() {
        return Ok(());
    }
    let mut arguments = vec!["restart", "--no-block"];
    arguments.extend(units.iter().map(String::as_str));
    systemctl(&arguments)
}

/// Infrastructure units and services to restart for a set of changed units.
///
/// Restarting an edge or netns unit also restarts its consumers and pod
/// members through their `Requires=`, and a socket its service; CIP-116
/// handover instances must not be caught by that.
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

/// Long-running services that failed or wait for an automatic restart. Those
/// just started must also run for one restart delay without a restart.
fn settle_failures(manifest: &Manifest, started: &BTreeSet<String>) -> Result<BTreeSet<String>> {
    let services = manifest
        .units
        .keys()
        .filter(|unit| is_long_running(manifest, unit))
        .map(String::as_str)
        .collect::<Vec<_>>();
    let properties = ["ActiveState", "SubState", "NRestarts", "RestartUSec"];
    let first = unit_properties(&services, &properties)?;
    let settle = first
        .iter()
        .zip(&services)
        .filter(|(_, unit)| started.contains(**unit))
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
    let mut current = first.clone();
    loop {
        let failed = current
            .iter()
            .zip(&first)
            .zip(&services)
            .filter(|((now, then), _)| {
                let value = |key: &str| now.get(key).map(String::as_str).unwrap_or_default();
                value("ActiveState") == "failed"
                    || value("SubState") == "auto-restart"
                    || now.get("NRestarts") != then.get("NRestarts")
            })
            .map(|(_, unit)| (*unit).to_owned())
            .collect::<BTreeSet<_>>();
        if !failed.is_empty() || Instant::now() >= deadline {
            return Ok(failed);
        }
        thread::sleep(SETTLE_POLL);
        current = unit_properties(&services, &properties)?;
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

/// Puts back the links of `before`, stops and forgets the units only `new`
/// had, and restarts the touched units that were active before.
fn restore(
    layout: &Layout,
    name: &str,
    before: &Journal,
    new: &Path,
    manifest: &Manifest,
    touched: &BTreeSet<String>,
) -> Result<()> {
    let now = linked(layout, name)?;
    let extra = now
        .units
        .keys()
        .filter(|unit| !before.links.units.contains_key(*unit))
        .cloned()
        .collect::<Vec<_>>();
    if before.links.units.is_empty() {
        let _ = systemctl(&["stop", &format!("cix-{name}.target")]);
    }
    if !extra.is_empty() {
        let mut arguments = vec!["stop"];
        arguments.extend(extra.iter().map(String::as_str));
        let _ = systemctl(&arguments);
    }
    for unit in &extra {
        unlink(&layout.units, unit)?;
    }
    for (unit, generation) in &before.links.units {
        link(layout, &layout.units, name, "units", unit, generation)?;
    }
    for fragment in now.network.keys() {
        if !before.links.network.contains_key(fragment) {
            unlink(&layout.network, fragment)?;
        }
    }
    for (fragment, generation) in &before.links.network {
        link(
            layout,
            &layout.network,
            name,
            "network",
            fragment,
            generation,
        )?;
    }
    systemctl(&["daemon-reload"])?;
    if !extra.is_empty() {
        let mut arguments = vec!["reset-failed"];
        arguments.extend(extra.iter().map(String::as_str));
        let _ = systemctl(&arguments);
    }
    reload_network(!before.links.network.is_empty(), !now.network.is_empty())?;
    if before.links.units.is_empty() {
        cleanup_edge_destinations(new)?;
        remove_closed_roots(manifest)?;
        return Ok(());
    }
    let again = touched
        .iter()
        .filter(|unit| before.active.contains(*unit))
        .cloned()
        .collect::<BTreeSet<_>>();
    let (services, infrastructure): (BTreeSet<_>, BTreeSet<_>) = again
        .into_iter()
        .partition(|unit| unit.ends_with(".service"));
    restart(&infrastructure)?;
    restart(&services)?;
    Ok(())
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
/// generation it came from, and forgets any unfinished run.
pub(crate) fn teardown(layout: &Layout, name: &str) -> Result<Links> {
    let links = linked(layout, name)?;
    let _ = systemctl(&["stop", &format!("cix-{name}.target")]);
    let mut units = links.units.keys().cloned().collect::<Vec<_>>();
    units.sort_by_key(|unit| stop_order(unit));
    if !units.is_empty() {
        let mut arguments = vec!["stop"];
        arguments.extend(units.iter().map(String::as_str));
        systemctl(&arguments)?;
    }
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

fn apply_sysusers(name: &str, generation: &Path) -> Result<()> {
    let fragment = generation
        .join("sysusers.d")
        .join(format!("cix-{name}.conf"));
    command("systemd-sysusers", &[fragment.to_string_lossy().as_ref()]).map(|_| ())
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
        let changes = changes(&before, &before, &two, &manifest).unwrap();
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
            super::changes(&back, &back, &two, &manifest)
                .unwrap()
                .changed,
            BTreeSet::from(["cix-a-web.service".to_owned()])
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
        let (read, unfinished) = baseline(&layout, "a").unwrap();
        assert!(unfinished);
        assert_eq!(read.links, journal.links);
        assert_eq!(read.active, journal.active);
        clear_journal(&layout, "a").unwrap();
        assert!(read_journal(&layout, "a").unwrap().is_none());
    }
}
