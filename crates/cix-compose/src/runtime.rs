use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::{self, ErrorKind, Read, Write},
    path::{Path, PathBuf},
};

use anyhow::{bail, Context, Result};
use cix_run::capabilities::HostCapabilities;
use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use sha2::Sha256;

use crate::{
    activation::{self, load_manifest, service_unit_name, Layout, Mode, Outcome},
    build_generation_with_closed_root,
    cli::CleanWhat,
    generation::{build_generation_with_leases, DirectoryBackingKind, Manifest},
    host::{
        self, active_generation, composite_directory, require_root, systemctl,
        validate_composite_name, Lock,
    },
    instances, load_and_check, names,
    network::PodLease,
    Compose, UpdateRequest,
};

const IPAM_STATE_PATH: &str = "/var/lib/cix-compose/ipam.json";

#[derive(Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct SecretState {
    salt: Vec<u8>,
    #[serde(default)]
    fingerprints: BTreeMap<String, String>,
}

#[derive(Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct IpamState {
    #[serde(default)]
    leases: BTreeMap<String, PodLease>,
}

pub fn check(store: &cix_index::Store, compose_path: &Path) -> Result<()> {
    let checked = load_and_check(store, compose_path, UpdateRequest::None)?;
    warn_check_warnings(&checked);
    println!(
        "compose {}: {} services, {} edges, valid",
        checked.compose.name,
        checked.services.len(),
        checked.edges.len()
    );
    Ok(())
}

pub fn diff(store: &cix_index::Store, compose_path: &Path, closed_root: bool) -> Result<()> {
    let checked = load_and_check(store, compose_path, UpdateRequest::None)?;
    warn_check_warnings(&checked);
    let old = active_generation(&checked.compose.name)?;
    if old.is_none() {
        println!("nothing of {} is active", checked.compose.name);
    }
    let old_manifest = old.as_deref().map(load_manifest).transpose()?;
    let capabilities = capabilities_for_diff(old_manifest.as_ref());
    let built =
        build_generation_with_closed_root(&checked, compose_path, &capabilities, closed_root)?;
    let sources = instances::sources(&checked.compose.name)?;
    let report = compare_generations(old.as_deref(), &built.store_path, &sources)?;
    if report.is_empty() {
        println!("no changes");
    } else {
        for line in report {
            println!("{line}");
        }
    }
    Ok(())
}

pub fn up(
    store: &cix_index::Store,
    compose_path: &Path,
    update: UpdateRequest,
    closed_root: bool,
) -> Result<()> {
    require_root("cix up")?;
    let name = Compose::load(compose_path)?.name;
    validate_composite_name(&name)?;
    let composite = Lock::composite(&name)?;
    let checked = load_and_check(store, compose_path, update)?;
    warn_check_warnings(&checked);
    validate_host_backing_exists(&checked)?;
    let taken = names::taken(&name)?;
    names::refuse_taken(&name, checked.services.keys(), &taken)?;
    names::refuse_data_under_an_old_name(Path::new("/"), &name, checked.services.keys(), &taken)?;
    let (secret_state, rotated) = secret_state(&checked)?;
    let lock_path = Compose::lock_path(compose_path);
    checked.lock.write(&lock_path)?;
    let capabilities = HostCapabilities::probe()?;
    let (leases, new_leases) = {
        let _host = Lock::host()?;
        allocate_ipam(&checked)?
    };
    let resolver_source = pod_resolver_source();
    let built = build_generation_with_leases(
        &checked,
        compose_path,
        &capabilities,
        closed_root,
        &leases,
        &resolver_source,
    );
    let host = Lock::host()?;
    activation::complete(&Layout::system(), &name)?;
    let built = match built {
        Ok(built) => built,
        Err(error) => {
            release_ipam(&new_leases)?;
            return Err(error);
        }
    };
    warn_degradations(&built.manifest);
    let generation = built.store_path.clone();
    let mut history = host::history(&name)?;
    if history.last() != Some(&generation) {
        history.push(generation.clone());
    }
    if let Some(active) = active_generation(&name)? {
        for service in handover_turned_on(&load_manifest(&active)?, &built.manifest) {
            eprintln!("note: {service}: {}", handover_gap());
        }
    }
    for service in &rotated {
        if built
            .manifest
            .services
            .get(service)
            .is_some_and(|service| service.handover.is_some())
        {
            eprintln!("note: the new secrets of {service} take effect at its next handover");
        }
    }
    let result =
        host::register_generation_gc_roots(&name, &generation, &built.manifest).and_then(|()| {
            activation::transition(
                &Layout::system(),
                &host,
                &name,
                &generation,
                &rotated,
                Mode::Transaction,
                &history,
                || save_secret_state(&name, &secret_state),
            )
        });
    let handovers = match result {
        Ok(Outcome::Done) => {
            println!("activated {name} from {}", generation.display());
            return Ok(());
        }
        Ok(Outcome::HandingOver(handovers)) => handovers,
        Err(error) => {
            let in_use = activation::in_use(&Layout::system(), &name)?;
            host::drop_unreferenced_gc_roots(&name, &generation, &in_use)?;
            if active_generation(&name)?.as_deref() != Some(generation.as_path()) {
                release_ipam(&new_leases)?;
            }
            return Err(error.context(format!("cix up {name} failed")));
        }
    };
    drop(host);
    drop(composite);
    watch_handovers(&name, &generation, &built.manifest, &handovers)
        .with_context(|| format!("cix up {name} failed"))?;
    println!("activated {name} from {}", generation.display());
    Ok(())
}

/// Waits without a lock until the `READY` hooks complete the handovers (CIP-116 §3.4).
/// Each service hands over on its own, within its own `within`. A candidate that exits
/// before `READY` fails only its own service: once no other is still on its way, the up
/// fails and the composite returns to `active`, where those that took over stay.
pub(crate) fn watch_handovers(
    name: &str,
    goal: &Path,
    manifest: &crate::generation::Manifest,
    services: &BTreeSet<String>,
) -> Result<()> {
    let mut limits = BTreeMap::new();
    for service in services {
        let handover = manifest
            .services
            .get(service)
            .and_then(|service| service.handover.as_ref())
            .with_context(|| format!("{service} has no handover in {}", goal.display()))?;
        limits.insert(service, cix_manifest::parse_duration(&handover.within)?);
    }
    let started = std::time::Instant::now();
    let mut announced = false;
    let mut all_took_over = None;
    loop {
        let mut waiting = Vec::new();
        let mut exited = Vec::new();
        let mut took_over = Vec::new();
        for service in services {
            instances::ready_again(name, service).with_context(|| {
                format!("the new instance of {service} said READY, but cix could not record it; both instances keep running")
            })?;
            let place = instances::read_record(name, service)?
                .with_context(|| format!("the record of {service} is gone"))?;
            if place.candidate.is_some() {
                waiting.push((service, place.target));
            } else if place.generation[&place.target] != goal {
                exited.push((service, place.target));
            } else {
                took_over.push(service.as_str());
            }
        }
        if waiting.is_empty() && exited.is_empty() {
            // The goal can be active already while an instance hands back to it.
            if active_generation(name)?.as_deref() == Some(goal) {
                return Ok(());
            }
            // The commit also waits for the targets that this up did not change.
            let since = *all_took_over.get_or_insert_with(std::time::Instant::now);
            let longest = limits.values().max().copied().unwrap_or_default();
            if since.elapsed() > longest {
                let took_over = took_over.join(", ");
                let targets = not_ready(name)?;
                if targets.is_empty() {
                    bail!(
                        "{took_over} took over, but the commit of {name} did not come within {}; the change stays open, and the next cix up commits it",
                        cix_manifest::format_duration(longest)
                    );
                }
                bail!(
                    "{took_over} took over, and the commit of {name} waits for {} to say READY; the change stays open, so that READY still commits it",
                    targets.join(", ")
                );
            }
            // The hook of the last READY commits, or whoever holds the lock does as it
            // lets go; a commit that failed in the hook is tried here once more.
            if let Some(_composite) = Lock::try_composite(name)? {
                let _host = Lock::host()?;
                activation::complete(&Layout::system(), name)?;
            }
            std::thread::sleep(std::time::Duration::from_millis(200));
            continue;
        }
        if waiting.is_empty() {
            let _composite = Lock::composite(name)?;
            let host = Lock::host()?;
            let layout = Layout::system();
            // While this waited for the lock, a later up or rollback may have opened
            // a change of its own, with a candidate that this must not stop.
            if activation::pending(&layout, name)?.as_deref() != Some(goal) {
                bail!(
                    "a later cix up or cix rollback of {name} stopped or replaced the new instance of {} before it said READY",
                    names(&exited)
                );
            }
            let active = activation::return_to_active(&layout, &host, name)?;
            let stayed = if took_over.is_empty() {
                String::new()
            } else {
                format!(
                    "; {} took over and stays, so the next cix up does only the rest",
                    took_over.join(", ")
                )
            };
            bail!(
                "the new instance of {} exited before it said READY; {} stays the target, and {name} returned to the active generation {}{stayed}",
                names(&exited),
                targets(&exited),
                active.display()
            );
        }
        if let Some((service, target)) = waiting
            .iter()
            .find(|(service, _)| started.elapsed() > limits[service])
        {
            let exited = if exited.is_empty() {
                String::new()
            } else {
                format!(
                    "; the new instance of {} exited before it said READY",
                    names(&exited)
                )
            };
            bail!(
                "{service} did not say READY within {}: {target} is still its target and both instances keep running; wait for it, or run cix rollback {name} to stop the new one{exited}",
                cix_manifest::format_duration(limits[service])
            );
        }
        if !announced && started.elapsed() > activation::WAIT_NOTICE {
            let longest = waiting
                .iter()
                .map(|(service, _)| limits[service])
                .max()
                .unwrap_or_default();
            eprintln!(
                "handing over {} of {name}; waiting up to {} for READY",
                names(&waiting),
                cix_manifest::format_duration(longest)
            );
            announced = true;
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
}

/// The targets whose current run has not said READY, as `blue of b`.
fn not_ready(name: &str) -> Result<Vec<String>> {
    let mut targets = Vec::new();
    for (service, place) in instances::records(name)? {
        let ready = instances::runs(name, &service)?
            .get(&place.target)
            .is_some_and(|run| run.ready);
        if !ready {
            targets.push(format!("{} of {service}", place.target));
        }
    }
    Ok(targets)
}

fn names(services: &[(&String, String)]) -> String {
    services
        .iter()
        .map(|(service, _)| service.as_str())
        .collect::<Vec<_>>()
        .join(", ")
}

/// Each service with the target it keeps, as `blue of b`.
fn targets(services: &[(&String, String)]) -> String {
    services
        .iter()
        .map(|(service, target)| format!("{target} of {service}"))
        .collect::<Vec<_>>()
        .join(", ")
}

fn warn_check_warnings(checked: &crate::CheckResult) {
    for warning in &checked.warnings {
        eprintln!("warning: {warning}");
    }
}

fn validate_host_backing_exists(checked: &crate::CheckResult) -> Result<()> {
    for (service, checked_service) in &checked.services {
        for (name, source) in &checked_service.secrets {
            let path = source
                .file
                .as_ref()
                .or(source.encrypted.as_ref())
                .expect("validated source");
            let metadata = fs::metadata(path).with_context(|| {
                format!(
                    "services.{service}.secrets.{name}: source {} must pre-exist",
                    path.display()
                )
            })?;
            if !metadata.is_file() {
                bail!(
                    "services.{service}.secrets.{name}: source {} must be a file",
                    path.display()
                );
            }
        }
        for claim in &checked_service.directories {
            let crate::directories::DirectoryBacking::Host { path, .. } = &claim.backing else {
                continue;
            };
            let metadata = fs::metadata(path).with_context(|| {
                format!(
                    "services.{service}.dirs.{}: host backing {} must pre-exist; cix never creates or chowns operator paths",
                    claim.path.display(),
                    path.display()
                )
            })?;
            if !metadata.is_dir() {
                bail!(
                    "services.{service}.dirs.{}: host backing {} must be a directory",
                    claim.path.display(),
                    path.display()
                );
            }
        }
    }
    Ok(())
}

fn secret_state(checked: &crate::CheckResult) -> Result<(SecretState, BTreeSet<String>)> {
    let path = secret_state_path(&checked.compose.name);
    let mut state = match fs::read(&path) {
        Ok(bytes) => {
            serde_json::from_slice(&bytes).context("parsing composite secret rotation state")?
        }
        Err(error) if error.kind() == ErrorKind::NotFound => SecretState::default(),
        Err(error) => return Err(error).context("reading composite secret rotation state"),
    };
    if state.salt.is_empty() {
        state.salt = random_salt()?;
    }
    let mut fingerprints = BTreeMap::new();
    let mut rotated = BTreeSet::new();
    for (service, checked_service) in &checked.services {
        for (name, source) in &checked_service.secrets {
            let path = source
                .file
                .as_ref()
                .or(source.encrypted.as_ref())
                .expect("validated source");
            let contents = fs::read(path)
                .with_context(|| format!("reading services.{service}.secrets.{name}"))?;
            let mut mac = Hmac::<Sha256>::new_from_slice(&state.salt)
                .expect("HMAC accepts arbitrary key length");
            mac.update(&contents);
            let fingerprint = hex(&mac.finalize().into_bytes());
            let key = format!("{service}/{name}");
            if state
                .fingerprints
                .get(&key)
                .is_some_and(|old| old != &fingerprint)
            {
                rotated.insert(service.clone());
            }
            fingerprints.insert(key, fingerprint);
        }
    }
    state.fingerprints = fingerprints;
    Ok((state, rotated))
}

fn save_secret_state(name: &str, state: &SecretState) -> Result<()> {
    host::write_durably(&secret_state_path(name), &serde_json::to_vec_pretty(state)?)
        .context("saving composite secret state")
}

fn secret_state_path(name: &str) -> PathBuf {
    composite_directory(name).join("secrets.json")
}

fn read_ipam() -> Result<IpamState> {
    match fs::read(IPAM_STATE_PATH) {
        Ok(contents) => serde_json::from_slice(&contents).context("parsing compose IPAM state"),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(IpamState::default()),
        Err(error) => Err(error).context("reading compose IPAM state"),
    }
}

fn write_ipam(state: &IpamState) -> Result<()> {
    let path = Path::new(IPAM_STATE_PATH);
    if state.leases.is_empty() {
        return match fs::remove_file(path) {
            Err(error) if error.kind() != ErrorKind::NotFound => {
                Err(error).context("removing empty compose IPAM state")
            }
            _ => Ok(()),
        };
    }
    host::write_durably(path, &serde_json::to_vec_pretty(state)?)
        .context("saving compose IPAM state")
}

/// Leases for every egress pod, and the keys of those this run created.
fn allocate_ipam(
    checked: &crate::CheckResult,
) -> Result<(BTreeMap<String, PodLease>, Vec<String>)> {
    let mut state = read_ipam()?;
    let mut used = state
        .leases
        .values()
        .map(|lease| lease.host)
        .collect::<BTreeSet<_>>();
    let mut selected = BTreeMap::new();
    let mut created = Vec::new();
    for pod in checked.pods.values().filter(|pod| pod.egress) {
        let key = if pod.path.is_empty() {
            checked.compose.name.clone()
        } else {
            format!("{}/{}", checked.compose.name, pod.path)
        };
        let lease = if let Some(lease) = state.leases.get(&key).copied() {
            lease
        } else {
            let host = (2..u16::MAX)
                .find(|candidate| !used.contains(candidate))
                .context("cix-owned 10.231.0.0/16 IPAM range is exhausted")?;
            let lease = PodLease { host };
            state.leases.insert(key.clone(), lease);
            created.push(key);
            used.insert(host);
            lease
        };
        selected.insert(pod.path.clone(), lease);
    }
    if !created.is_empty() {
        write_ipam(&state)?;
    }
    Ok((selected, created))
}

fn release_ipam(keys: &[String]) -> Result<()> {
    if keys.is_empty() {
        return Ok(());
    }
    let mut state = read_ipam()?;
    for key in keys {
        state.leases.remove(key);
    }
    write_ipam(&state)
}

fn pod_resolver_source() -> PathBuf {
    let uplink = PathBuf::from("/run/systemd/resolve/resolv.conf");
    if uplink.is_file() {
        uplink
    } else {
        PathBuf::from("/etc/resolv.conf")
    }
}

fn random_salt() -> Result<Vec<u8>> {
    let mut bytes = vec![0_u8; 32];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    Ok(bytes)
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn warn_degradations(manifest: &Manifest) {
    for degradation in &manifest.degradations {
        eprintln!(
            "warning: unit {}: dropped {}: {}; this service shares the host PID namespace (D36 degraded fallback)",
            degradation.unit, degradation.property, degradation.reason
        );
    }
}

fn capabilities_for_diff(manifest: Option<&Manifest>) -> HostCapabilities {
    manifest
        .and_then(|manifest| {
            manifest
                .degradations
                .iter()
                .find(|degradation| degradation.property == "PrivatePIDs=yes")
        })
        .map(|degradation| {
            HostCapabilities::private_pids_with_persistent_directories_unsupported(
                &degradation.reason,
            )
        })
        .unwrap_or_else(HostCapabilities::all_supported)
}

/// Returns to the generation that was active before the active one; with
/// nothing active, to the one before the newest.
pub fn rollback(name: &str, stop_first: bool) -> Result<()> {
    require_root("cix rollback")?;
    validate_composite_name(name)?;
    let composite = Lock::composite(name)?;
    let host = Lock::host()?;
    let layout = Layout::system();
    activation::complete(&layout, name)?;
    let aborted = activation::abort(&layout, &host, name)?;
    if aborted.is_none() {
        // A READY between the complete above and the abort finished the handover: the
        // rollback goes back from the version it committed.
        activation::complete(&layout, name)?;
    }
    activation::stop_leaving(&host, name)?;
    let mut history = host::history(name)?;
    let index = host::rollback_target(&history).with_context(|| match history.last() {
        Some(last) => format!(
            "composite {name:?} has no generation before {}",
            last.display()
        ),
        None => format!("composite {name:?} has no generation to roll back"),
    })?;
    history.truncate(index + 1);
    let previous = history[index].clone();
    if let Some((active, toward)) = aborted {
        // A handover back that hangs on the lease goes on with --stop-first; any other
        // abort has already returned to the version before.
        if !(stop_first && toward.contains(&previous)) {
            println!(
                "stopped the new instances of {name}; it stays at {}",
                active.display()
            );
            return Ok(());
        }
    }
    if stop_first {
        activation::stop_first(&host, name, &previous)?;
    }
    let outcome = activation::transition(
        &layout,
        &host,
        name,
        &previous,
        &BTreeSet::new(),
        Mode::Transaction,
        &history,
        || Ok(()),
    )
    .with_context(|| format!("cix rollback {name} failed"))?;
    if let Outcome::HandingOver(handovers) = outcome {
        drop(host);
        drop(composite);
        watch_handovers(name, &previous, &load_manifest(&previous)?, &handovers)
            .with_context(|| format!("cix rollback {name} failed"))?;
    }
    println!("rolled back {name} to {}", previous.display());
    Ok(())
}

pub fn down(name: &str, purge: bool, yes: bool) -> Result<()> {
    require_root("cix down")?;
    validate_composite_name(name)?;
    let _composite = Lock::composite(name)?;
    let layout = Layout::system();
    let generation = host::active_or_latest_generation(name)?;
    let links = activation::linked(&layout, name)?;
    if generation.is_none() && links.is_empty() {
        bail!("composite {name:?} has no generation");
    }
    let purge_paths = if purge {
        let Some(generation) = &generation else {
            bail!("composite {name:?} has no generation that names its data; nothing to purge");
        };
        let paths = purge_paths(&load_manifest(generation)?);
        confirm_purge(name, &paths, yes)?;
        paths
    } else {
        Vec::new()
    };
    let host = Lock::host()?;
    host::clear_active(name)?;
    activation::teardown(&layout, &host, name)?;
    if purge {
        remove_owned_paths(&purge_paths)?;
        println!(
            "stopped {name}; purged cix-owned private and shared role data; generations retained"
        );
    } else {
        println!("stopped {name}; generations retained");
    }
    Ok(())
}

/// Brings up the active generation of each named composite, or of every one,
/// without building or fetching. One that fails does not stop the others.
pub fn activate(names: &[String], all: bool) -> Result<()> {
    require_root("cix activate")?;
    let names = if all {
        host::active_composites()?
    } else {
        for name in names {
            validate_composite_name(name)?;
        }
        names.to_vec()
    };
    let layout = Layout::system();
    let mut failed = Vec::new();
    for name in &names {
        let result = (|| {
            let _composite = Lock::composite(name)?;
            let host = Lock::host()?;
            // Before active is read: a handover that finished is committed first. A record
            // that cannot be read stops only its own service, in the transition below.
            if let Err(error) = activation::complete(&layout, name) {
                eprintln!("warning: could not tell whether {name} completed a handover: {error:#}");
            }
            let generation = active_generation(name)?
                .with_context(|| format!("composite {name:?} has no active generation"))?;
            // A generation of an older cix has no roots for what its units name.
            for kept in host::history(name)?.iter().chain([&generation]) {
                let roots = load_manifest(kept)
                    .and_then(|manifest| host::register_generation_gc_roots(name, kept, &manifest));
                if let Err(error) = roots {
                    eprintln!("warning: keeping {}: {error:#}", kept.display());
                }
            }
            activation::transition(
                &layout,
                &host,
                name,
                &generation,
                &BTreeSet::new(),
                Mode::Activate,
                &[],
                || Ok(()),
            )?;
            Ok::<_, anyhow::Error>(generation)
        })();
        match result {
            Ok(generation) => println!("activated {name} from {}", generation.display()),
            Err(error) => {
                eprintln!("error: activating {name}: {error:#}");
                failed.push(name.as_str());
            }
        }
    }
    if names.is_empty() {
        println!("no active composites");
    }
    if !failed.is_empty() {
        bail!("could not activate: {}", failed.join(" "));
    }
    Ok(())
}

/// Drops all but the newest `keep` generations, never the current or the
/// active one, together with their GC roots.
pub fn prune(name: Option<&str>, keep: usize) -> Result<()> {
    require_root("cix prune")?;
    let names = match name {
        Some(name) => {
            validate_composite_name(name)?;
            vec![name.to_owned()]
        }
        None => host::known_composites()?,
    };
    for name in names {
        let _composite = Lock::composite(&name)?;
        let _host = Lock::host()?;
        let in_use = activation::in_use(&Layout::system(), &name)?;
        let pruned = host::prune_composite(&name, keep, &in_use)?;
        println!(
            "pruned {name}: {} generations, {} GC-root sets",
            pruned.generations, pruned.roots
        );
    }
    println!("run nix-store --gc to reclaim the store paths");
    Ok(())
}

pub fn clean(name: &str, what: CleanWhat) -> Result<()> {
    require_root("cix clean")?;
    validate_composite_name(name)?;
    let _composite = Lock::composite(name)?;
    let generation = host::active_or_latest_generation(name)?
        .with_context(|| format!("composite {name:?} has no generation"))?;
    let manifest = load_manifest(&generation)?;
    let (role, systemd_what) = match what {
        CleanWhat::Cache => (Some(crate::directories::DirectoryRole::Cache), "cache"),
        CleanWhat::Logs => (Some(crate::directories::DirectoryRole::Logs), "logs"),
        CleanWhat::State => {
            bail!(
                "refusing to clean STATEDIR: durable state is not expendable; use cix down {name} --purge --yes to remove this composite's cix-owned private state"
            )
        }
        CleanWhat::Dir => {
            bail!(
                "refusing to clean DIR: DIR is operator-supplied data; remove it with the operator's own lifecycle tooling"
            )
        }
        CleanWhat::Shared => {
            bail!(
                "refusing to clean shared data: shared surfaces are durable; use cix down {name} --purge --yes to remove this composite"
            )
        }
    };
    let mut stopped = BTreeSet::new();
    let mut cleaned = BTreeSet::new();
    for (service, declaration) in &manifest.services {
        if !declaration.directories.iter().any(|directory| {
            directory.role == role && directory.backing == DirectoryBackingKind::Private
        }) {
            continue;
        }
        let unit = service_unit_name(name, service);
        if declaration.handover.is_none() {
            stopped.insert(unit.clone());
            cleaned.insert(unit);
            continue;
        }
        // Both instances share the directories of the service, so the target cleans them.
        let Some(place) = instances::read_record(name, service)? else {
            continue;
        };
        stopped.extend(
            instances::runs(name, service)?
                .into_keys()
                .map(|instance| instances::unit_name(&unit, &instance)),
        );
        let target = instances::unit_name(&unit, &place.target);
        stopped.insert(target.clone());
        cleaned.insert(target);
    }
    if !cleaned.is_empty() {
        let mut stop_arguments = vec!["stop"];
        stop_arguments.extend(stopped.iter().map(String::as_str));
        systemctl(&stop_arguments)?;
        let mut arguments = vec!["clean", "--what", systemd_what];
        arguments.extend(cleaned.iter().map(String::as_str));
        systemctl(&arguments)?;
    }
    println!("cleaned {systemd_what} directories for {name}");
    Ok(())
}

fn purge_paths(manifest: &Manifest) -> Vec<PathBuf> {
    manifest
        .services
        .values()
        .flat_map(|service| service.directories.iter())
        .filter(|directory| {
            matches!(
                directory.backing,
                DirectoryBackingKind::Private | DirectoryBackingKind::Shared
            )
        })
        .map(|directory| directory.host_path.clone())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

fn confirm_purge(name: &str, paths: &[PathBuf], yes: bool) -> Result<()> {
    println!("cix down {name} --purge will remove these cix-owned paths:");
    for path in paths {
        println!("  {}", path.display());
    }
    if yes {
        return Ok(());
    }
    eprint!("Type {name} to confirm purge: ");
    io::stderr().flush()?;
    let mut confirmation = String::new();
    io::stdin().read_line(&mut confirmation)?;
    if confirmation.trim() != name {
        bail!("purge not confirmed; no paths were removed");
    }
    Ok(())
}

fn remove_owned_paths(paths: &[PathBuf]) -> Result<()> {
    for path in paths {
        match fs::remove_dir_all(path) {
            Ok(()) => {}
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("purging cix-owned directory {}", path.display()))
            }
        }
    }
    Ok(())
}

/// `sources` names, for each instance unit, the generation it runs from, or `None` for
/// one that runs nothing: an instance compares with what runs, not with `active`.
fn compare_generations(
    old: Option<&Path>,
    new: &Path,
    sources: &BTreeMap<String, Option<PathBuf>>,
) -> Result<Vec<String>> {
    let new_manifest = load_manifest(new)?;
    let old_manifest = old.map(load_manifest).transpose()?;
    let old_units: BTreeSet<String> = old_manifest
        .as_ref()
        .map(|manifest| manifest.units.keys().cloned().collect())
        .unwrap_or_default();
    let new_units = new_manifest.units.keys().cloned().collect::<BTreeSet<_>>();
    let mut report = Vec::new();
    for unit in old_units.difference(&new_units) {
        report.push(format!("unit removed: {unit}"));
    }
    for unit in new_units.difference(&old_units) {
        report.push(format!("unit added: {unit}"));
    }
    if let Some(old_path) = old {
        for unit in old_units.intersection(&new_units) {
            let source = match sources.get(unit) {
                Some(Some(source)) => source.as_path(),
                Some(None) => continue,
                None => old_path,
            };
            if fs::read(source.join("units").join(unit))? != fs::read(new.join("units").join(unit))?
            {
                report.push(format!("unit changed: {unit}"));
            }
        }
    }

    let old_services = old_manifest.as_ref().map(|manifest| &manifest.services);
    let names = old_services
        .into_iter()
        .flat_map(|services| services.keys())
        .chain(new_manifest.services.keys())
        .cloned()
        .collect::<BTreeSet<_>>();
    for name in names {
        let old_path = old_services
            .and_then(|services| services.get(&name))
            .map(|service| service.store_path.as_str())
            .unwrap_or("-");
        let new_path = new_manifest
            .services
            .get(&name)
            .map(|service| service.store_path.as_str())
            .unwrap_or("-");
        if old_path != new_path {
            report.push(format!("service {name}: {old_path} -> {new_path}"));
        }
        let old_shm = old_services
            .and_then(|services| services.get(&name))
            .and_then(|service| service.shm.as_deref());
        let new_shm = new_manifest
            .services
            .get(&name)
            .and_then(|service| service.shm.as_deref());
        if old_shm != new_shm {
            report.push(format!(
                "service {name}: shm {} -> {}",
                old_shm.unwrap_or("default"),
                new_shm.unwrap_or("default")
            ));
        }
    }
    if let Some(old) = &old_manifest {
        report.extend(
            handover_turned_on(old, &new_manifest)
                .into_iter()
                .map(|service| format!("service {service}: {}", handover_gap())),
        );
    }
    Ok(report)
}

/// The services that run without `handover` in `old` and have it in `new`.
fn handover_turned_on<'a>(
    old: &crate::generation::Manifest,
    new: &'a crate::generation::Manifest,
) -> Vec<&'a str> {
    new.services
        .iter()
        .filter(|(name, service)| {
            service.handover.is_some()
                && old
                    .services
                    .get(*name)
                    .is_some_and(|old| old.handover.is_none())
        })
        .map(|(name, _)| name.as_str())
        .collect()
}

fn handover_gap() -> &'static str {
    "handover turns on: cix stops the service, then starts it as blue, so this one change has a gap"
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use crate::generation::{ManifestDegradation, ManifestService, ManifestUnit, UnitKind};

    use super::*;

    fn generation(
        root: &Path,
        service_path: &str,
        service_text: &str,
        extra: Option<&str>,
    ) -> PathBuf {
        let path = root.join(service_path.trim_start_matches("/nix/store/"));
        fs::create_dir_all(path.join("units")).unwrap();
        let mut units = BTreeMap::from([(
            "cix-stack-web.service".into(),
            ManifestUnit {
                kind: UnitKind::Service,
                service: Some("web".into()),
                scheduled: false,
            },
        )]);
        fs::write(path.join("units/cix-stack-web.service"), service_text).unwrap();
        if let Some(name) = extra {
            units.insert(
                name.into(),
                ManifestUnit {
                    kind: UnitKind::Socket,
                    service: Some("web".into()),
                    scheduled: false,
                },
            );
            fs::write(path.join("units").join(name), "socket").unwrap();
        }
        let manifest = Manifest {
            name: "stack".into(),
            units,
            services: BTreeMap::from([(
                "web".into(),
                ManifestService {
                    item_service: "app".into(),
                    store_path: service_path.into(),
                    nar_hash: service_path.into(),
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
            serde_json::to_vec_pretty(&manifest).unwrap(),
        )
        .unwrap();
        path
    }

    #[test]
    fn diff_reports_unit_and_store_item_changes() {
        let directory = tempfile::tempdir().unwrap();
        let old = generation(
            directory.path(),
            "/nix/store/old-web",
            "old service",
            Some("cix-stack-old.socket"),
        );
        let new = generation(
            directory.path(),
            "/nix/store/new-web",
            "new service",
            Some("cix-stack-new.socket"),
        );
        let report = compare_generations(Some(&old), &new, &BTreeMap::new()).unwrap();
        assert_eq!(
            report,
            [
                "unit removed: cix-stack-old.socket",
                "unit added: cix-stack-new.socket",
                "unit changed: cix-stack-web.service",
                "service web: /nix/store/old-web -> /nix/store/new-web",
            ]
        );
    }

    #[test]
    fn diff_says_that_turning_handover_on_has_a_gap() {
        let directory = tempfile::tempdir().unwrap();
        let old = generation(directory.path(), "/nix/store/web", "service", None);
        let new = directory.path().join("handover");
        fs::create_dir_all(new.join("units")).unwrap();
        fs::copy(
            old.join("units/cix-stack-web.service"),
            new.join("units/cix-stack-web.service"),
        )
        .unwrap();
        let mut manifest = load_manifest(&old).unwrap();
        manifest.services.get_mut("web").unwrap().handover =
            Some(crate::generation::ManifestHandover {
                within: "10s".into(),
                retire: None,
            });
        fs::write(
            new.join("manifest.json"),
            serde_json::to_vec_pretty(&manifest).unwrap(),
        )
        .unwrap();
        let report = compare_generations(Some(&old), &new, &BTreeMap::new()).unwrap();
        assert_eq!(
            report,
            ["service web: handover turns on: cix stops the service, then starts it as blue, so this one change has a gap"]
        );
    }

    #[test]
    fn diff_reuses_the_active_generation_capability_decision() {
        let directory = tempfile::tempdir().unwrap();
        let generation = generation(directory.path(), "/nix/store/old-web", "old service", None);
        let mut manifest = load_manifest(&generation).unwrap();
        manifest.degradations.push(ManifestDegradation {
            unit: "cix-stack-web.service".into(),
            property: "PrivatePIDs=yes".into(),
            reason: "synthetic realization failure".into(),
        });

        assert_eq!(
            capabilities_for_diff(Some(&manifest))
                .private_pids_with_persistent_directories
                .unsupported_reason(),
            Some("synthetic realization failure")
        );
        assert_eq!(
            capabilities_for_diff(None),
            HostCapabilities::all_supported()
        );
    }
}
