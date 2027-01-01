use std::{
    collections::{BTreeMap, BTreeSet},
    net::SocketAddr,
    path::{Path, PathBuf},
};

use anyhow::{bail, Context, Result};
use cix_index::Output;
use cix_manifest::{ManifestKind, Service};
use cix_run::config::ResolvedConfig;

use crate::{
    directories::{
        materialize_directories, validate_shared_directories, DirectoryBacking, DirectoryClaim,
    },
    model::{
        Child, Compose, ComposeService, Edge, Lock, LockedService, Network, Publish, SecretSource,
        UpdatePolicy,
    },
    network::{
        parse_publish_binding, validate_collisions, CheckedPod, CheckedPublish, PublishKind,
    },
};

#[derive(Clone, Debug, Default)]
pub enum UpdateRequest {
    #[default]
    None,
    All,
    Path(String),
    Paths(BTreeSet<String>),
}

#[derive(Clone, Debug)]
pub struct CheckedService {
    pub store_path: PathBuf,
    pub item_service: String,
    pub spec: Service,
    pub config: ResolvedConfig,
    pub directories: Vec<DirectoryClaim>,
    pub secrets: BTreeMap<String, SecretSource>,
    pub declaration: ComposeService,
    pub pod: Option<String>,
    pub egress: bool,
    /// The item's `CLAIM loopback`, or the operator's `"loopback": true`.
    pub loopback: bool,
    pub kind: ManifestKind,
    /// The `shm.group`, scoped to the compose group that declares the service.
    pub shm_group: Option<String>,
}

#[derive(Clone, Debug)]
pub struct CheckResult {
    pub compose: Compose,
    pub lock: Lock,
    pub services: BTreeMap<String, CheckedService>,
    pub edges: BTreeMap<String, Edge>,
    /// Relative group paths. The empty path is the deployment root.
    pub groups: BTreeSet<String>,
    pub pods: BTreeMap<String, CheckedPod>,
    pub publishes: Vec<CheckedPublish>,
    pub warnings: Vec<String>,
}

pub fn load_and_check(
    store: &cix_index::Store,
    compose_path: &Path,
    update: UpdateRequest,
) -> Result<CheckResult> {
    let compose = Compose::load(compose_path)?;
    let existing = Lock::load_optional(&Compose::lock_path(compose_path))?.unwrap_or_default();
    check_with_calendar(
        &compose,
        &existing,
        &update,
        &|reference| cix_index::resolve_with(store, reference),
        &validate_calendar,
    )
}

#[cfg(test)]
pub(crate) fn check_with(
    compose: &Compose,
    existing: &Lock,
    update: &UpdateRequest,
    resolver: &dyn Fn(&str) -> Result<Output>,
) -> Result<CheckResult> {
    check_with_calendar(compose, existing, update, resolver, &|_| Ok(()))
}

fn check_with_calendar(
    compose: &Compose,
    existing: &Lock,
    update: &UpdateRequest,
    resolver: &dyn Fn(&str) -> Result<Output>,
    calendar_validator: &dyn Fn(&str) -> Result<()>,
) -> Result<CheckResult> {
    let mut builder = TreeBuilder {
        existing,
        update,
        resolver,
        calendar_validator,
        lock: Lock::default(),
        services: BTreeMap::new(),
        edges: BTreeMap::new(),
        groups: BTreeSet::new(),
        pods: BTreeMap::new(),
        publishes: Vec::new(),
        known_paths: BTreeSet::new(),
        warnings: Vec::new(),
    };
    let root_exports = builder.walk_group(GroupWalk {
        path: "",
        children: &compose.children,
        edges: &compose.edges,
        secrets: &compose.secrets,
        network: compose.network,
        publish: &compose.publish,
        inherited_pod: None,
        depth: 0,
    })?;
    builder.collect_host_publishes("", root_exports)?;
    builder.validate_update_paths()?;
    let TreeBuilder {
        lock,
        services,
        edges,
        groups,
        mut pods,
        publishes,
        mut warnings,
        ..
    } = builder;
    let declared_secrets = services
        .values()
        .flat_map(|service| service.spec.secrets.keys().cloned())
        .collect::<BTreeSet<_>>();
    for name in compose
        .secrets
        .keys()
        .filter(|name| !declared_secrets.contains(*name))
    {
        warnings.push(format!(
            "secrets.{name}: supplied but no resolved service declares it; CIP-81 treats this as a LOUD loosening"
        ));
    }
    validate_edges(&edges, &services)?;
    validate_shared_directories(&services)?;
    validate_shm_groups(&services)?;
    for (path, service) in &services {
        let loopback = service.loopback;
        if let Some(pod_path) = &service.pod {
            pods.get_mut(pod_path)
                .expect("service pod was registered")
                .egress |= service.egress;
            if loopback {
                warnings.push(format!(
                    "children.{path}: CLAIM loopback inside a pod reaches the pod's own loopback, never the host's"
                ));
            }
        } else if service.egress && !loopback {
            cix_run::network::refuse_closed_loopback_probe(&service.spec)
                .with_context(|| format!("children.{path}"))?;
            warnings.push(format!(
                "children.{path}: egress outside a pod dials out over the host network; it binds only its declared ports and cannot reach host loopback or cix's pods, unless the item declares CLAIM loopback or compose gives it \"loopback\": true; the host's other addresses and abstract unix sockets stay reachable, so a service that must be kept from them belongs in a pod without egress (CIP-115)"
            ));
        }
    }
    validate_collisions(&services, &publishes)?;
    Ok(CheckResult {
        compose: compose.clone(),
        lock,
        services,
        edges,
        groups,
        pods,
        publishes,
        warnings,
    })
}

struct TreeBuilder<'a> {
    existing: &'a Lock,
    update: &'a UpdateRequest,
    resolver: &'a dyn Fn(&str) -> Result<Output>,
    calendar_validator: &'a dyn Fn(&str) -> Result<()>,
    lock: Lock,
    services: BTreeMap<String, CheckedService>,
    edges: BTreeMap<String, Edge>,
    groups: BTreeSet<String>,
    pods: BTreeMap<String, CheckedPod>,
    publishes: Vec<CheckedPublish>,
    known_paths: BTreeSet<String>,
    warnings: Vec<String>,
}

#[derive(Clone, Debug)]
struct Surface {
    service: String,
    name: String,
    kind: PublishKind,
    protocol: Option<cix_manifest::Protocol>,
    binding: Option<SocketAddr>,
    pod: Option<String>,
}

struct GroupWalk<'a> {
    path: &'a str,
    children: &'a BTreeMap<String, Child>,
    edges: &'a BTreeMap<String, Edge>,
    secrets: &'a BTreeMap<String, SecretSource>,
    network: Option<Network>,
    publish: &'a BTreeMap<String, Publish>,
    inherited_pod: Option<&'a str>,
    depth: usize,
}

impl TreeBuilder<'_> {
    fn walk_group(&mut self, walk: GroupWalk<'_>) -> Result<BTreeMap<String, Surface>> {
        if walk.depth > 64 {
            bail!("children: compose nesting exceeds the maximum depth of 64");
        }
        self.groups.insert(walk.path.to_owned());
        if !walk.path.is_empty() {
            self.known_paths.insert(walk.path.to_owned());
        }
        let pod = if walk.network == Some(Network::Pod) {
            self.pods.insert(
                walk.path.to_owned(),
                CheckedPod {
                    path: walk.path.to_owned(),
                    egress: false,
                },
            );
            Some(walk.path)
        } else {
            walk.inherited_pod
        };
        let mut child_surfaces = BTreeMap::new();
        for (name, child) in walk.children {
            let path = join_path(walk.path, name);
            self.known_paths.insert(path.clone());
            let surfaces = match child {
                Child::Item(declaration) => {
                    self.resolve_item(&path, declaration, walk.secrets, pod)?
                }
                Child::Compose(reference) => {
                    let locked = self.resolve_reference(
                        &path,
                        &reference.compose,
                        reference.update,
                        "compose",
                    )?;
                    let artifact_path = Path::new(&locked.store_path).join("cix.json");
                    let nested = Compose::load_artifact(&artifact_path).with_context(|| {
                        format!(
                            "children.{}.compose: resolved artifact {} must contain cix.json",
                            path, reference.compose
                        )
                    })?;
                    let mut surfaces = self.walk_group(GroupWalk {
                        path: &path,
                        children: &nested.children,
                        edges: &nested.edges,
                        secrets: &nested.secrets,
                        network: nested.network,
                        publish: &nested.publish,
                        inherited_pod: pod,
                        depth: walk.depth + 1,
                    })?;
                    apply_bindings(&path, &mut surfaces, &reference.bind)?;
                    surfaces
                }
                Child::Group(group) => {
                    let mut surfaces = self.walk_group(GroupWalk {
                        path: &path,
                        children: &group.children,
                        edges: &group.edges,
                        secrets: &group.secrets,
                        network: group.network,
                        publish: &group.publish,
                        inherited_pod: pod,
                        depth: walk.depth + 1,
                    })?;
                    apply_bindings(&path, &mut surfaces, &group.bind)?;
                    surfaces
                }
            };
            if pod.is_none() {
                self.collect_host_publishes(
                    &path,
                    surfaces
                        .iter()
                        .map(|(name, surface)| (name.clone(), surface.clone())),
                )?;
            }
            child_surfaces.insert(name.clone(), surfaces);
        }
        self.flatten_edges(walk.path, walk.edges)?;
        let mut exports = BTreeMap::new();
        for (name, declaration) in walk.publish {
            let child = child_surfaces
                .get(&declaration.child)
                .expect("model validated publish child");
            let surface = child.get(&declaration.port).with_context(|| {
                format!(
                    "publish.{}: child {:?} has no port or listener surface {:?}",
                    join_path(walk.path, name),
                    declaration.child,
                    declaration.port
                )
            })?;
            if surface.protocol == Some(cix_manifest::Protocol::Udp) {
                bail!(
                    "publish.{} selects UDP port {:?}; compose publish currently supports TCP only",
                    join_path(walk.path, name),
                    declaration.port
                );
            }
            exports.insert(name.clone(), surface.clone());
        }
        Ok(exports)
    }

    fn resolve_item(
        &mut self,
        path: &str,
        declaration: &ComposeService,
        secrets: &BTreeMap<String, SecretSource>,
        pod: Option<&str>,
    ) -> Result<BTreeMap<String, Surface>> {
        let locked = self.resolve_reference(path, &declaration.item, declaration.update, "item")?;
        let store_path = PathBuf::from(&locked.store_path);
        let spec = cix_manifest::Spec::load(&store_path)
            .with_context(|| format!("children.{path}.item: invalid item {}", declaration.item))?;
        validate_schedule(path, declaration, spec.kind, self.calendar_validator)?;
        let (item_service, service) = spec.select_service(None).with_context(|| {
            format!("children.{path}.item: D41 requires the resolved item to contain one service")
        })?;
        reject_secret_env_delivery(path, declaration)?;
        let resolved_secrets = resolve_secrets(path, service, secrets)?;
        let env = declaration
            .env
            .iter()
            .map(|(key, value)| format!("{key}={value}"))
            .collect::<Vec<_>>();
        let bindings = declaration
            .bind
            .iter()
            .map(|(key, value)| format!("{key}={value}"))
            .collect::<Vec<_>>();
        let config = if pod.is_some() {
            ResolvedConfig::resolve_compose(service, &env, &[])
        } else {
            ResolvedConfig::resolve(service, &env, &bindings)
        }
        .with_context(|| format!("children.{path}"))?;
        let mut directories =
            materialize_directories(path, declaration, service, &mut self.warnings)?;
        let group_path = path.rsplit_once('/').map(|(group, _)| group).unwrap_or("");
        for claim in &mut directories {
            if let DirectoryBacking::Shared { name } = &mut claim.backing {
                *name = join_path(group_path, name);
            }
        }
        if spec.kind == ManifestKind::App && declaration.restart.is_some() {
            bail!(
                "children.{path}.restart: {} is an APP, which runs to completion and is never restarted; restart tunes SERVICE items",
                declaration.item
            );
        }
        let shm_group = declaration
            .shm
            .as_ref()
            .and_then(|shm| shm.group.as_deref())
            .map(|group| join_path(group_path, group));
        let declared_egress = service.has_claim("egress");
        let egress = declaration.egress.unwrap_or(declared_egress);
        if declaration.egress == Some(true) && !declared_egress {
            self.warnings.push(format!(
                "children.{path}.egress: LOUD capability grant: the item did not declare CLAIM egress (D49a)"
            ));
        }
        let declared_loopback = service.has_claim("loopback");
        match declaration.loopback {
            Some(false) => bail!(
                "children.{path}.loopback: only true means something, and it opens host loopback; leave the field out otherwise (compose cannot take back an item's CLAIM loopback)"
            ),
            Some(true) if pod.is_some() => bail!(
                "children.{path}.loopback: inside a pod loopback is the pod's own, so opening the host's means nothing here; leave the field out"
            ),
            Some(true) if declared_loopback => self.warnings.push(format!(
                "children.{path}.loopback: the item already declares CLAIM loopback, so this adds nothing"
            )),
            Some(true) => self.warnings.push(format!(
                "children.{path}.loopback: LOUD capability grant: the item did not declare CLAIM loopback; every service on host loopback is reachable (CIP-115)"
            )),
            None => {}
        }
        let loopback = declared_loopback || declaration.loopback == Some(true);
        if declaration.handover.is_some() {
            if spec.kind == ManifestKind::App {
                bail!(
                    "children.{path}.handover: {} is an APP, which runs to completion; handover is for a SERVICE that keeps running",
                    declaration.item
                );
            }
            let Some(readiness) = &service.readiness else {
                bail!(
                    "children.{path}.handover: {} declares no READINESS, so nothing would say READY and no instance would ever take over",
                    declaration.item
                );
            };
            if readiness.probe.probe_type != cix_manifest::ProbeType::Notify {
                bail!(
                    "children.{path}.handover: {} says READY by a {} probe, which the old instance answers too, since both share the network; with handover the program says READY itself (READINESS notify) once it holds the lease",
                    declaration.item,
                    match readiness.probe.probe_type {
                        cix_manifest::ProbeType::Http => "http",
                        _ => "tcp",
                    }
                );
            }
            if let Some(listener) = service.listeners.keys().next() {
                bail!(
                    "children.{path}.handover: listener {listener:?} is a socket that systemd passes to one service, so two instances cannot share it; with handover the program binds its ports itself"
                );
            }
        }
        self.services.insert(
            path.to_owned(),
            CheckedService {
                store_path,
                item_service: item_service.to_owned(),
                spec: service.clone(),
                config: config.clone(),
                directories,
                secrets: resolved_secrets,
                declaration: declaration.clone(),
                pod: pod.map(str::to_owned),
                egress,
                loopback,
                kind: spec.kind,
                shm_group,
            },
        );
        let mut surfaces = BTreeMap::new();
        for name in service.listeners.keys() {
            surfaces.insert(
                name.clone(),
                Surface {
                    service: path.to_owned(),
                    name: name.clone(),
                    kind: PublishKind::Listener,
                    protocol: None,
                    binding: pod
                        .and_then(|_| declaration.bind.get(name))
                        .map(|value| parse_publish_binding(path, name, value))
                        .transpose()?,
                    pod: pod.map(str::to_owned),
                },
            );
        }
        for name in service.ports.keys() {
            let Some(target) = config.ports.get(name).copied() else {
                bail!("children.{path}: port {name:?} has no resolved internal value");
            };
            surfaces.insert(
                name.clone(),
                Surface {
                    service: path.to_owned(),
                    name: name.clone(),
                    kind: PublishKind::Port { target },
                    protocol: Some(service.ports[name].protocol),
                    binding: pod
                        .and_then(|_| declaration.bind.get(name))
                        .map(|value| parse_publish_binding(path, name, value))
                        .transpose()?,
                    pod: pod.map(str::to_owned),
                },
            );
        }
        if pod.is_some() {
            for name in declaration.bind.keys() {
                if !surfaces.contains_key(name) {
                    bail!(
                        "children.{path}.bind.{name}: target is neither a declared port nor listener"
                    );
                }
            }
        }
        Ok(surfaces)
    }

    fn resolve_reference(
        &mut self,
        path: &str,
        reference: &str,
        policy: UpdatePolicy,
        field: &str,
    ) -> Result<LockedService> {
        let explicitly_updated = update_contains(self.update, path);
        let reusable = policy == UpdatePolicy::Pin
            && !explicitly_updated
            && self
                .existing
                .paths
                .get(path)
                .is_some_and(|locked| locked.reference == reference);
        let locked = if reusable {
            self.existing.paths[path].clone()
        } else {
            let output = (self.resolver)(reference)
                .with_context(|| format!("children.{path}.{field}: resolving {reference}"))?;
            LockedService {
                reference: reference.to_owned(),
                store_path: output.store_path,
                nar_hash: output.nar_hash,
            }
        };
        self.lock.paths.insert(path.to_owned(), locked.clone());
        Ok(locked)
    }

    fn collect_host_publishes(
        &mut self,
        prefix: &str,
        surfaces: impl IntoIterator<Item = (String, Surface)>,
    ) -> Result<()> {
        for (exported_name, surface) in surfaces {
            let Some(pod) = surface.pod else {
                continue;
            };
            let Some(address) = surface.binding else {
                continue;
            };
            let name = if prefix.is_empty() {
                exported_name
            } else {
                format!("{prefix}/{exported_name}")
            };
            if self
                .publishes
                .iter()
                .any(|published| published.name == name)
            {
                continue;
            }
            self.publishes.push(CheckedPublish {
                name,
                service: surface.service,
                surface: surface.name,
                address,
                pod,
                kind: surface.kind,
            });
        }
        Ok(())
    }

    fn flatten_edges(&mut self, prefix: &str, edges: &BTreeMap<String, Edge>) -> Result<()> {
        for (edge_name, edge) in edges {
            let producer = flatten_endpoint(prefix, &self.services, &edge.producer.child)
                .with_context(|| {
                    format!("edges.{}.producer.child", join_path(prefix, edge_name))
                })?;
            let mut consumers = BTreeMap::new();
            for (consumer, config) in &edge.consumers {
                let path =
                    flatten_endpoint(prefix, &self.services, consumer).with_context(|| {
                        format!(
                            "edges.{}.consumers.{consumer}",
                            join_path(prefix, edge_name)
                        )
                    })?;
                consumers.insert(path, config.clone());
            }
            self.edges.insert(
                join_path(prefix, edge_name),
                Edge {
                    producer: crate::model::Producer {
                        child: producer,
                        path: edge.producer.path.clone(),
                    },
                    consumers,
                },
            );
        }
        Ok(())
    }

    fn validate_update_paths(&self) -> Result<()> {
        match self.update {
            UpdateRequest::Path(path) => {
                if !self.known_paths.contains(path) {
                    bail!("--update-lock: path {path:?} is not declared in the compose tree");
                }
            }
            UpdateRequest::Paths(paths) => {
                for path in paths {
                    if !self.known_paths.contains(path) {
                        bail!("--update-lock: path {path:?} is not declared in the compose tree");
                    }
                }
            }
            UpdateRequest::None | UpdateRequest::All => {}
        }
        Ok(())
    }
}

fn apply_bindings(
    path: &str,
    surfaces: &mut BTreeMap<String, Surface>,
    bindings: &BTreeMap<String, String>,
) -> Result<()> {
    for (name, value) in bindings {
        let surface = surfaces.get_mut(name).with_context(|| {
            format!("children.{path}.bind.{name}: child group publishes no surface {name:?}")
        })?;
        surface.binding = Some(parse_publish_binding(path, name, value)?);
    }
    Ok(())
}

fn join_path(prefix: &str, name: &str) -> String {
    if prefix.is_empty() {
        name.to_owned()
    } else {
        format!("{prefix}/{name}")
    }
}

fn update_contains(update: &UpdateRequest, path: &str) -> bool {
    let contains = |selected: &str| path == selected || path.starts_with(&format!("{selected}/"));
    match update {
        UpdateRequest::None => false,
        UpdateRequest::All => true,
        UpdateRequest::Path(selected) => contains(selected),
        UpdateRequest::Paths(selected) => selected.iter().any(|selected| contains(selected)),
    }
}

fn flatten_endpoint(
    prefix: &str,
    services: &BTreeMap<String, CheckedService>,
    name: &str,
) -> Result<String> {
    let path = join_path(prefix, name);
    if services.contains_key(&path) {
        Ok(path)
    } else {
        bail!("unknown leaf child path {name:?}")
    }
}

fn resolve_secrets(
    service_name: &str,
    service: &Service,
    supplied: &BTreeMap<String, SecretSource>,
) -> Result<BTreeMap<String, SecretSource>> {
    let mut resolved = BTreeMap::new();
    for name in service.secrets.keys() {
        let source = supplied.get(name).with_context(|| {
            format!("services.{service_name}.secrets.{name}: declared by item but not supplied by compose")
        })?;
        resolved.insert(name.clone(), source.clone());
    }
    Ok(resolved)
}

fn reject_secret_env_delivery(
    service_name: &str,
    declaration: &crate::model::ComposeService,
) -> Result<()> {
    for name in declaration.env.keys() {
        let upper = name.to_ascii_uppercase();
        if [
            "SECRET",
            "TOKEN",
            "PASSWORD",
            "CREDENTIAL",
            "PRIVATE_KEY",
            "API_KEY",
        ]
        .iter()
        .any(|needle| upper.contains(needle))
        {
            bail!(
                "services.{service_name}.env.{name}: secret-shaped values must use CIP-81 credentials, not compose env or .env"
            );
        }
    }
    Ok(())
}

fn validate_shm_groups(services: &BTreeMap<String, CheckedService>) -> Result<()> {
    for (path, service) in services {
        let Some(group) = service.shm_group.as_deref() else {
            continue;
        };
        // The holder's unit is cix-<compose>-shm-<group>, the name a service at shm/<group> has.
        let clash = format!("shm/{group}");
        if services.contains_key(&clash) {
            bail!(
                "children.{path}.shm.group: the group {group:?} needs the unit name that children.{clash} already has; rename the group or the compose group \"shm\""
            );
        }
    }
    let mut sizes: BTreeMap<&str, (&str, &str)> = BTreeMap::new();
    for (path, service) in services {
        let (Some(group), Some(size)) = (
            service.shm_group.as_deref(),
            service
                .declaration
                .shm
                .as_ref()
                .and_then(|shm| shm.size.as_deref()),
        ) else {
            continue;
        };
        if let Some((other, other_size)) = sizes.insert(group, (path, size)) {
            if other_size != size {
                bail!(
                    "children.{path}.shm.size: {size:?} differs from {other_size:?} of children.{other}, which names the same group {group:?}; a group has one size, so give it once or the same on every member"
                );
            }
        }
    }
    Ok(())
}

fn validate_schedule(
    service_name: &str,
    declaration: &crate::model::ComposeService,
    kind: ManifestKind,
    calendar_validator: &dyn Fn(&str) -> Result<()>,
) -> Result<()> {
    let Some(schedule) = declaration.schedule.as_deref() else {
        return Ok(());
    };
    if kind != ManifestKind::App {
        bail!("services.{service_name}.schedule: schedule is only valid for manifest kind app");
    }
    calendar_validator(schedule).with_context(|| {
        format!("services.{service_name}.schedule: invalid OnCalendar expression {schedule:?}")
    })
}

fn validate_calendar(schedule: &str) -> Result<()> {
    let output = match std::process::Command::new("systemd-analyze")
        .args(["calendar", schedule])
        .output()
    {
        Ok(output) => output,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            eprintln!(
                "note: systemd-analyze is unavailable; skipping OnCalendar validation and leaving it to activation"
            );
            return Ok(());
        }
        Err(error) => return Err(error).context("invoking systemd-analyze calendar"),
    };
    if output.status.success() {
        return Ok(());
    }
    let message = String::from_utf8_lossy(&output.stderr);
    bail!("{}", message.trim());
}

fn validate_edges(
    edges: &BTreeMap<String, Edge>,
    services: &BTreeMap<String, CheckedService>,
) -> Result<()> {
    let mut destinations: BTreeMap<(&str, &Path), &str> = BTreeMap::new();
    for (edge_name, edge) in edges {
        let producer = &services[&edge.producer.child];
        let declared = producer
            .spec
            .dirs
            .run
            .as_deref()
            .unwrap_or_default()
            .iter()
            .any(|path| path == &edge.producer.path);
        if !declared {
            bail!(
                "edges.{edge_name}.producer.path: {} is not declared in children.{}.dirs.run",
                edge.producer.path.display(),
                edge.producer.child
            );
        }
        record_destination(
            &mut destinations,
            &edge.producer.child,
            &edge.producer.path,
            edge_name,
        )?;
        for (consumer, config) in &edge.consumers {
            let path = config.path.as_deref().unwrap_or(&edge.producer.path);
            record_destination(&mut destinations, consumer, path, edge_name)?;
        }
    }
    Ok(())
}

fn record_destination<'a>(
    destinations: &mut BTreeMap<(&'a str, &'a Path), &'a str>,
    service: &'a str,
    path: &'a Path,
    edge: &'a str,
) -> Result<()> {
    if let Some(previous) = destinations.insert((service, path), edge) {
        bail!(
            "edges.{edge}: service {service:?} path {} is already used by edge {previous:?}",
            path.display()
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::{cell::RefCell, fs};

    use super::*;

    fn output(path: &Path, hash: &str) -> Output {
        Output {
            store_path: path.display().to_string(),
            nar_hash: hash.into(),
            drv_path: None,
        }
    }

    fn write_item(root: &Path, name: &str, spec: &str) -> PathBuf {
        let path = root.join(name);
        fs::create_dir_all(&path).unwrap();
        fs::write(path.join("cix-manifest.json"), spec).unwrap();
        path
    }

    fn compose(services: &str, edges: &str) -> Compose {
        serde_json::from_str(&format!(
            r#"{{"cixCompose":1,"name":"stack","children":{services},"edges":{edges}}}"#
        ))
        .unwrap()
    }

    fn item_spec(service: &str) -> String {
        format!(r#"{{"cixManifest":0,{service}}}"#)
    }

    #[test]
    fn lock_lifecycle_respects_pin_track_and_update() {
        let directory = tempfile::tempdir().unwrap();
        let pin = write_item(
            directory.path(),
            "pin",
            &item_spec(r#""start":["/nix/store/fake/bin/app"]"#),
        );
        let track = write_item(
            directory.path(),
            "track",
            &item_spec(r#""start":["/nix/store/fake/bin/app"]"#),
        );
        let compose = compose(
            r#"{
                "pin":{"item":"pin:v1"},
                "track":{"item":"track:v1","update":"track"}
            }"#,
            "{}",
        );
        // The injected resolver is Fn rather than FnMut, so this local call
        // log uses interior mutability without widening the production API.
        let calls = RefCell::new(Vec::new());
        let resolver = |reference: &str| {
            calls.borrow_mut().push(reference.to_owned());
            Ok(if reference.starts_with("pin") {
                output(&pin, "pin-new")
            } else {
                output(&track, "track-new")
            })
        };
        let old = Lock {
            paths: BTreeMap::from([
                (
                    "pin".into(),
                    LockedService {
                        reference: "pin:v1".into(),
                        store_path: pin.display().to_string(),
                        nar_hash: "pin-old".into(),
                    },
                ),
                (
                    "track".into(),
                    LockedService {
                        reference: "track:v1".into(),
                        store_path: track.display().to_string(),
                        nar_hash: "track-old".into(),
                    },
                ),
            ]),
        };

        let checked = check_with(&compose, &old, &UpdateRequest::None, &resolver).unwrap();
        assert_eq!(checked.lock.paths["pin"].nar_hash, "pin-old");
        assert_eq!(checked.lock.paths["track"].nar_hash, "track-new");
        assert_eq!(&*calls.borrow(), &["track:v1"]);

        calls.borrow_mut().clear();
        let checked = check_with(
            &compose,
            &old,
            &UpdateRequest::Path("pin".into()),
            &resolver,
        )
        .unwrap();
        assert_eq!(checked.lock.paths["pin"].nar_hash, "pin-new");
        assert_eq!(
            &*calls.borrow(),
            &["pin:v1".to_owned(), "track:v1".to_owned()]
        );

        calls.borrow_mut().clear();
        let checked = check_with(
            &compose,
            &old,
            &UpdateRequest::Paths(BTreeSet::from(["pin".into()])),
            &resolver,
        )
        .unwrap();
        assert_eq!(checked.lock.paths["pin"].nar_hash, "pin-new");
        assert_eq!(
            &*calls.borrow(),
            &["pin:v1".to_owned(), "track:v1".to_owned()]
        );
    }

    #[test]
    fn semantic_checks_cover_edges_env_required_bind_and_invalid_specs() {
        let directory = tempfile::tempdir().unwrap();
        let valid = write_item(
            directory.path(),
            "valid",
            &item_spec(
                r#""start":["/nix/store/fake/bin/app"],"env":{"NEEDED":{"required":true}},"listeners":{"http":{"type":"stream"}},"dirs":{"run":["/run/app"]}"#,
            ),
        );
        let invalid = write_item(directory.path(), "invalid", r#"{"cixManifest":99}"#);
        let resolver = |reference: &str| {
            Ok(if reference == "invalid:v1" {
                output(&invalid, "invalid")
            } else {
                output(&valid, "valid")
            })
        };

        let missing_required = compose(
            r#"{"a":{"item":"valid:v1","bind":{"http":"127.0.0.1:8080"}}}"#,
            "{}",
        );
        assert!(format!(
            "{:#}",
            check_with(
                &missing_required,
                &Lock::default(),
                &UpdateRequest::None,
                &resolver
            )
            .unwrap_err()
        )
        .contains("required environment variable"));

        let undeclared_env = compose(
            r#"{"a":{"item":"valid:v1","env":{"NEEDED":"x","NOPE":"x"},"bind":{"http":"127.0.0.1:8080"}}}"#,
            "{}",
        );
        assert!(format!(
            "{:#}",
            check_with(
                &undeclared_env,
                &Lock::default(),
                &UpdateRequest::None,
                &resolver
            )
            .unwrap_err()
        )
        .contains("undeclared variable"));

        let bad_edge = compose(
            r#"{"a":{"item":"valid:v1","env":{"NEEDED":"x"},"bind":{"http":"127.0.0.1:8080"}}}"#,
            r#"{"db":{"producer":{"child":"missing","path":"/run/app"},"consumers":{"a":{}}}}"#,
        );
        assert!(format!(
            "{:#}",
            check_with(&bad_edge, &Lock::default(), &UpdateRequest::None, &resolver).unwrap_err()
        )
        .contains("unknown leaf child"));

        let bad_path = compose(
            r#"{
                "a":{"item":"valid:v1","env":{"NEEDED":"x"},"bind":{"http":"127.0.0.1:8080"}},
                "b":{"item":"valid:v1","env":{"NEEDED":"x"},"bind":{"http":"127.0.0.1:8081"}}
            }"#,
            r#"{"db":{"producer":{"child":"a","path":"/run/wrong"},"consumers":{"b":{}}}}"#,
        );
        assert!(
            check_with(&bad_path, &Lock::default(), &UpdateRequest::None, &resolver)
                .unwrap_err()
                .to_string()
                .contains("not declared")
        );

        let invalid_item = compose(r#"{"a":{"item":"invalid:v1"}}"#, "{}");
        assert!(format!(
            "{:#}",
            check_with(
                &invalid_item,
                &Lock::default(),
                &UpdateRequest::None,
                &resolver
            )
            .unwrap_err()
        )
        .contains("unsupported cixManifest"));
    }

    #[test]
    fn secrets_require_declaration_and_make_undeclared_supply_loud() {
        let directory = tempfile::tempdir().unwrap();
        let item = write_item(
            directory.path(),
            "item",
            &item_spec(
                r#""start":["/nix/store/fake/bin/app"],"secrets":{"db-password":{"as":"DB_PASSWORD_FILE"}}"#,
            ),
        );
        let resolver = |_reference: &str| Ok(output(&item, "item"));
        let missing = compose(r#"{"app":{"item":"app:v1"}}"#, "{}");
        let error = check_with(&missing, &Lock::default(), &UpdateRequest::None, &resolver)
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("declared by item but not supplied"),
            "{error}"
        );

        let supplied: Compose = serde_json::from_str(r#"{
            "cixCompose":1,"name":"stack",
            "children":{"app":{"item":"app:v1"}},
            "secrets":{"db-password":{"file":"/run/keys/db"},"stray":{"encrypted":"/run/keys/stray"}}
        }"#).unwrap();
        let checked =
            check_with(&supplied, &Lock::default(), &UpdateRequest::None, &resolver).unwrap();
        assert_eq!(checked.services["app"].secrets.len(), 1);
        assert!(checked
            .warnings
            .iter()
            .any(|warning| warning.contains("stray") && warning.contains("LOUD")));
    }

    #[test]
    fn schedules_require_apps_and_a_valid_calendar() {
        let directory = tempfile::tempdir().unwrap();
        let service = write_item(
            directory.path(),
            "service",
            &item_spec(r#""start":["/nix/store/fake/bin/service"]"#),
        );
        let app = write_item(
            directory.path(),
            "app",
            &item_spec(r#""kind":"app","start":["/nix/store/fake/bin/app"]"#),
        );
        let resolver = |reference: &str| {
            Ok(if reference == "service:v1" {
                output(&service, "service")
            } else {
                output(&app, "app")
            })
        };

        let service_schedule = compose(
            r#"{"worker":{"item":"service:v1","schedule":"daily"}}"#,
            "{}",
        );
        let error = check_with_calendar(
            &service_schedule,
            &Lock::default(),
            &UpdateRequest::None,
            &resolver,
            &|_| Ok(()),
        )
        .unwrap_err()
        .to_string();
        assert!(
            error.contains("only valid for manifest kind app"),
            "{error}"
        );

        let app_schedule = compose(r#"{"worker":{"item":"app:v1","schedule":"daily"}}"#, "{}");
        let error = format!(
            "{:#}",
            check_with_calendar(
                &app_schedule,
                &Lock::default(),
                &UpdateRequest::None,
                &resolver,
                &|schedule| anyhow::bail!("{schedule} is not a calendar"),
            )
            .unwrap_err()
        );
        assert!(error.contains("services.worker.schedule"), "{error}");
        assert!(error.contains("not a calendar"), "{error}");
    }

    #[test]
    fn detects_port_and_bind_collisions_independent_of_service_order() {
        let directory = tempfile::tempdir().unwrap();
        let port = write_item(
            directory.path(),
            "port",
            &item_spec(
                r#""start":["/nix/store/fake/bin/app"],"ports":{"http":{"value":8080,"protocol":"tcp"}}"#,
            ),
        );
        let listener = write_item(
            directory.path(),
            "listener",
            &item_spec(
                r#""start":["/nix/store/fake/bin/app"],"listeners":{"http":{"type":"stream"}}"#,
            ),
        );
        let resolver = |reference: &str| {
            Ok(if reference.starts_with("port") {
                output(&port, reference)
            } else {
                output(&listener, reference)
            })
        };
        for services in [
            r#"{"a":{"item":"port:v1"},"z":{"item":"port:v2"}}"#,
            r#"{"a":{"item":"port:v2"},"z":{"item":"port:v1"}}"#,
        ] {
            let error = check_with(
                &compose(services, "{}"),
                &Lock::default(),
                &UpdateRequest::None,
                &resolver,
            )
            .unwrap_err()
            .to_string();
            assert!(error.contains("host port 8080"), "{error}");
        }
        for services in [
            r#"{"a":{"item":"listener:v1","bind":{"http":"0.0.0.0:9000"}},"z":{"item":"listener:v2","bind":{"http":"127.0.0.1:9000"}}}"#,
            r#"{"a":{"item":"listener:v2","bind":{"http":"127.0.0.1:9000"}},"z":{"item":"listener:v1","bind":{"http":"0.0.0.0:9000"}}}"#,
        ] {
            let error = check_with(
                &compose(services, "{}"),
                &Lock::default(),
                &UpdateRequest::None,
                &resolver,
            )
            .unwrap_err()
            .to_string();
            assert!(error.contains("collides"), "{error}");
        }
    }

    #[test]
    fn directory_checks_require_identity_and_make_degradation_loud() {
        let directory = tempfile::tempdir().unwrap();
        let item = write_item(
            directory.path(),
            "item",
            &item_spec(
                r#""start":["/nix/store/fake/bin/app"],"dirs":{"state":["/var/lib/app"],"cache":["/var/cache/app"],"data":[{"path":"/media","ro":false}]}"#,
            ),
        );
        let resolver = |_reference: &str| Ok(output(&item, "item"));
        let host_without_identity = compose(
            r#"{"web":{"item":"item:v1","dirs":{"/var/lib/app":{"host":"/srv/app"},"/media":{"host":"/srv/media"}}}}"#,
            "{}",
        );
        let error = check_with(
            &host_without_identity,
            &Lock::default(),
            &UpdateRequest::None,
            &resolver,
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("static identity"), "{error}");

        let degraded = compose(
            r#"{"web":{"item":"item:v1","identity":"operator","dirs":{"/var/lib/app":{"as":"cache"},"/media":{"shared":"uploads"}}}}"#,
            "{}",
        );
        let checked =
            check_with(&degraded, &Lock::default(), &UpdateRequest::None, &resolver).unwrap();
        assert!(checked
            .warnings
            .iter()
            .any(|warning| warning.contains("LOUD durability degradation")));

        let bad_shared = compose(
            r#"{"web":{"item":"item:v1","dirs":{"/var/lib/app":{"shared":"uploads"},"/media":{"shared":"uploads"}}}}"#,
            "{}",
        );
        let error = check_with(
            &bad_shared,
            &Lock::default(),
            &UpdateRequest::None,
            &resolver,
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("members disagree on role"), "{error}");
    }

    #[test]
    fn locks_every_ref_by_path_and_updates_only_the_selected_subtree() {
        let directory = tempfile::tempdir().unwrap();
        let item = write_item(
            directory.path(),
            "shared-item",
            &item_spec(r#""start":["/nix/store/fake/bin/app"]"#),
        );
        let artifact = directory.path().join("suite");
        fs::create_dir_all(&artifact).unwrap();
        fs::write(
            artifact.join("cix.json"),
            r#"{"cixCompose":1,"name":"advisory-name","children":{"leaf":{"item":"same:v1"}}}"#,
        )
        .unwrap();
        fs::write(artifact.join("cix.lock"), b"this advisory lock is ignored").unwrap();
        let root: Compose = serde_json::from_str(
            r#"{
              "cixCompose": 1,
              "name": "root",
              "children": {
                "inline": {"children": {
                  "a": {"item": "same:v1"},
                  "b": {"item": "same:v1"}
                }},
                "sealed": {"compose": "suite:v1"}
              }
            }"#,
        )
        .unwrap();
        let old = Lock {
            paths: BTreeMap::from([
                (
                    "inline/a".into(),
                    LockedService {
                        reference: "same:v1".into(),
                        store_path: item.display().to_string(),
                        nar_hash: "a-old".into(),
                    },
                ),
                (
                    "inline/b".into(),
                    LockedService {
                        reference: "same:v1".into(),
                        store_path: item.display().to_string(),
                        nar_hash: "b-old".into(),
                    },
                ),
                (
                    "sealed".into(),
                    LockedService {
                        reference: "suite:v1".into(),
                        store_path: artifact.display().to_string(),
                        nar_hash: "suite-old".into(),
                    },
                ),
                (
                    "sealed/leaf".into(),
                    LockedService {
                        reference: "same:v1".into(),
                        store_path: item.display().to_string(),
                        nar_hash: "leaf-old".into(),
                    },
                ),
            ]),
        };
        // The injected resolver is Fn rather than FnMut, so this local call
        // log uses interior mutability without widening the production API.
        let calls = RefCell::new(Vec::new());
        let resolver = |reference: &str| {
            calls.borrow_mut().push(reference.to_owned());
            Ok(if reference == "suite:v1" {
                output(&artifact, "suite-new")
            } else {
                output(&item, "item-new")
            })
        };

        let checked = check_with(&root, &old, &UpdateRequest::None, &resolver).unwrap();
        assert!(calls.borrow().is_empty());
        assert_eq!(
            checked.services.keys().cloned().collect::<Vec<_>>(),
            ["inline/a", "inline/b", "sealed/leaf"]
        );
        assert_eq!(checked.lock.paths.len(), 4);

        let checked = check_with(
            &root,
            &old,
            &UpdateRequest::Path("inline/a".into()),
            &resolver,
        )
        .unwrap();
        assert_eq!(checked.lock.paths["inline/a"].nar_hash, "item-new");
        assert_eq!(checked.lock.paths["inline/b"].nar_hash, "b-old");
        assert_eq!(&*calls.borrow(), &["same:v1"]);

        calls.borrow_mut().clear();
        let checked = check_with(
            &root,
            &old,
            &UpdateRequest::Path("sealed".into()),
            &resolver,
        )
        .unwrap();
        assert_eq!(checked.lock.paths["sealed"].nar_hash, "suite-new");
        assert_eq!(checked.lock.paths["sealed/leaf"].nar_hash, "item-new");
        assert_eq!(&*calls.borrow(), &["suite:v1", "same:v1"]);
    }

    fn check_children(item: &Path, children: &str) -> Result<CheckResult> {
        let compose: Compose = serde_json::from_str(&format!(
            r#"{{"cixCompose":1,"name":"stack","children":{children}}}"#
        ))
        .unwrap();
        check_with(&compose, &Lock::default(), &UpdateRequest::None, &|_| {
            Ok(output(item, "hash"))
        })
    }

    #[test]
    fn restart_is_refused_for_an_app() {
        let directory = tempfile::tempdir().unwrap();
        let app = write_item(
            directory.path(),
            "job",
            r#"{"cixManifest":0,"kind":"app","start":["/nix/store/fake/bin/job"]}"#,
        );
        let error = check_children(&app, r#"{"job":{"item":"job:v1","restart":false}}"#)
            .unwrap_err()
            .to_string();
        assert!(error.contains("runs to completion"), "{error}");
        let checked = check_children(&app, r#"{"job":{"item":"job:v1"}}"#).unwrap();
        assert_eq!(checked.services["job"].kind, ManifestKind::App);
    }

    #[test]
    fn shm_groups_are_scoped_like_shared_directories_and_have_one_size() {
        let directory = tempfile::tempdir().unwrap();
        let item = write_item(
            directory.path(),
            "server",
            &item_spec(r#""start":["/nix/store/fake/bin/app"]"#),
        );
        let checked = check_children(
            &item,
            r#"{"a":{"item":"server:v1","shm":{"group":"bus","size":"64M"}},
               "b":{"item":"server:v1","shm":{"group":"bus"}},
               "inner":{"children":{"c":{"item":"server:v1","shm":{"group":"bus","size":"32M"}}}}}"#,
        )
        .unwrap();
        assert_eq!(checked.services["a"].shm_group.as_deref(), Some("bus"));
        assert_eq!(checked.services["b"].shm_group.as_deref(), Some("bus"));
        assert_eq!(
            checked.services["inner/c"].shm_group.as_deref(),
            Some("inner/bus")
        );
        let error = check_children(
            &item,
            r#"{"a":{"item":"server:v1","shm":{"group":"bus","size":"64M"}},
               "b":{"item":"server:v1","shm":{"group":"bus","size":"32M"}}}"#,
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("a group has one size"), "{error}");
    }

    #[test]
    fn host_egress_teaches_loopback_instead_of_calling_itself_a_no_op() {
        let directory = tempfile::tempdir().unwrap();
        let egress = write_item(
            directory.path(),
            "egress",
            &item_spec(r#""start":["/nix/store/fake/bin/app"],"claims":["egress"]"#),
        );
        let checked = check_children(&egress, r#"{"client":{"item":"egress:v1"}}"#).unwrap();
        assert!(
            checked.warnings.iter().any(|warning| warning.contains(
                "unless the item declares CLAIM loopback or compose gives it \"loopback\": true"
            )),
            "{:?}",
            checked.warnings
        );
        assert!(!checked
            .warnings
            .iter()
            .any(|warning| warning.contains("no-op")));
        let loopback = write_item(
            directory.path(),
            "loopback",
            &item_spec(r#""start":["/nix/store/fake/bin/app"],"claims":["egress","loopback"]"#),
        );
        let checked = check_children(&loopback, r#"{"client":{"item":"loopback:v1"}}"#).unwrap();
        assert!(checked.warnings.is_empty(), "{:?}", checked.warnings);
    }

    #[test]
    fn the_operator_opens_loopback_outside_a_pod_and_nowhere_it_means_nothing() {
        let directory = tempfile::tempdir().unwrap();
        let egress = write_item(
            directory.path(),
            "egress",
            &item_spec(r#""start":["/nix/store/fake/bin/app"],"claims":["egress"]"#),
        );
        let checked = check_children(
            &egress,
            r#"{"client":{"item":"egress:v1","loopback":true}}"#,
        )
        .unwrap();
        assert!(checked.services["client"].loopback);
        assert_eq!(
            checked.warnings,
            ["children.client.loopback: LOUD capability grant: the item did not declare CLAIM loopback; every service on host loopback is reachable (CIP-115)"]
        );

        let error = check_children(
            &egress,
            r#"{"client":{"item":"egress:v1","loopback":false}}"#,
        )
        .unwrap_err()
        .to_string();
        assert!(
            error.contains("children.client.loopback: only true means something"),
            "{error}"
        );
        let error = check_children(
            &egress,
            r#"{"pod":{"network":"pod","children":{"client":{"item":"egress:v1","loopback":true}}}}"#,
        )
        .unwrap_err()
        .to_string();
        assert!(
            error.contains("children.pod/client.loopback: inside a pod"),
            "{error}"
        );

        let claimed = write_item(
            directory.path(),
            "claimed",
            &item_spec(r#""start":["/nix/store/fake/bin/app"],"claims":["egress","loopback"]"#),
        );
        let checked = check_children(
            &claimed,
            r#"{"client":{"item":"claimed:v1","loopback":true}}"#,
        )
        .unwrap();
        assert_eq!(
            checked.warnings,
            ["children.client.loopback: the item already declares CLAIM loopback, so this adds nothing"]
        );
    }

    #[test]
    fn handover_needs_a_service_that_says_ready_and_binds_its_own_ports() {
        let directory = tempfile::tempdir().unwrap();
        let ready = write_item(
            directory.path(),
            "ready",
            &item_spec(
                r#""start":["/nix/store/fake/bin/app"],"readiness":{"type":"notify","timeout":"30s"}"#,
            ),
        );
        let checked = check_children(
            &ready,
            r#"{"alerts":{"item":"ready:v1","handover":{"within":"20s"}}}"#,
        )
        .unwrap();
        assert!(checked.services["alerts"].declaration.handover.is_some());

        let silent = write_item(
            directory.path(),
            "silent",
            &item_spec(r#""start":["/nix/store/fake/bin/app"]"#),
        );
        let error = check_children(&silent, r#"{"alerts":{"item":"silent:v1","handover":{}}}"#)
            .unwrap_err();
        let error = format!("{error:#}");
        assert!(error.contains("declares no READINESS"), "{error}");

        for (kind, target) in [
            ("http", "http://127.0.0.1:8080/"),
            ("tcp", "tcp://127.0.0.1:8080"),
        ] {
            let probed = write_item(
                directory.path(),
                kind,
                &item_spec(&format!(
                    r#""start":["/nix/store/fake/bin/app"],"readiness":{{"type":"{kind}","target":"{target}","timeout":"30s"}}"#
                )),
            );
            let error = check_children(
                &probed,
                &format!(r#"{{"alerts":{{"item":"{kind}:v1","handover":{{}}}}}}"#),
            )
            .unwrap_err();
            let error = format!("{error:#}");
            assert!(
                error.contains(&format!(
                    "says READY by a {kind} probe, which the old instance answers too"
                )),
                "{error}"
            );
        }

        let listening = write_item(
            directory.path(),
            "listening",
            &item_spec(
                r#""start":["/nix/store/fake/bin/app"],"readiness":{"type":"notify","timeout":"30s"},"listeners":{"http":{"type":"stream"}}"#,
            ),
        );
        let error = check_children(
            &listening,
            r#"{"alerts":{"item":"listening:v1","bind":{"http":"127.0.0.1:8080"},"handover":{}}}"#,
        )
        .unwrap_err();
        let error = format!("{error:#}");
        assert!(
            error.contains("children.alerts.handover: listener \"http\""),
            "{error}"
        );
    }

    #[test]
    fn a_probe_on_closed_host_loopback_is_refused_at_check_and_the_grant_opens_it() {
        let directory = tempfile::tempdir().unwrap();
        let egress = write_item(
            directory.path(),
            "probed",
            &item_spec(
                r#""start":["/nix/store/fake/bin/app"],"claims":["egress"],"ports":{"http":{"value":8080,"protocol":"tcp"}},"readiness":{"type":"http","target":"http://127.0.0.1:8080/healthz","timeout":"10s"}"#,
            ),
        );
        let error = format!(
            "{:#}",
            check_children(&egress, r#"{"web":{"item":"probed:v1"}}"#).unwrap_err()
        );
        assert!(
            error.starts_with("children.web: READINESS probes"),
            "{error}"
        );
        assert!(error.contains(r#""loopback": true in compose"#), "{error}");
        check_children(&egress, r#"{"web":{"item":"probed:v1","loopback":true}}"#).unwrap();
        check_children(
            &egress,
            r#"{"pod":{"network":"pod","children":{"web":{"item":"probed:v1"}}}}"#,
        )
        .unwrap();
    }

    #[test]
    fn an_shm_group_cannot_take_the_unit_name_of_a_service() {
        let directory = tempfile::tempdir().unwrap();
        let server = write_item(
            directory.path(),
            "server",
            &item_spec(r#""start":["/nix/store/fake/bin/app"]"#),
        );
        let error = check_children(
            &server,
            r#"{"a":{"item":"server:v1","shm":{"group":"bus"}},
               "shm":{"children":{"bus":{"item":"server:v1"}}}}"#,
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("children.a.shm.group"), "{error}");
        assert!(error.contains("children.shm/bus"), "{error}");
    }

    #[test]
    fn nearest_pod_ancestor_scopes_ports_and_egress() {
        let directory = tempfile::tempdir().unwrap();
        let item = write_item(
            directory.path(),
            "server",
            &item_spec(
                r#""start":["/nix/store/fake/bin/app"],"ports":{"http":{"value":8080,"protocol":"tcp"}},"claims":["egress"]"#,
            ),
        );
        let compose: Compose = serde_json::from_str(
            r#"{
              "cixCompose": 1,
              "name": "pods",
              "children": {
                "host": {"item": "server:v1"},
                "outer": {
                  "network": "pod",
                  "children": {
                    "api": {"item": "server:v1", "egress": false},
                    "inner": {
                      "network": "pod",
                      "children": {"api": {"item": "server:v1"}}
                    }
                  }
                }
              }
            }"#,
        )
        .unwrap();
        let checked = check_with(&compose, &Lock::default(), &UpdateRequest::None, &|_| {
            Ok(output(&item, "hash"))
        })
        .unwrap();

        assert_eq!(checked.services["host"].pod, None);
        assert_eq!(checked.services["outer/api"].pod.as_deref(), Some("outer"));
        assert_eq!(
            checked.services["outer/inner/api"].pod.as_deref(),
            Some("outer/inner")
        );
        assert!(!checked.services["outer/api"].egress);
        assert!(checked.services["outer/inner/api"].egress);
        assert!(!checked.pods["outer"].egress);
        assert!(checked.pods["outer/inner"].egress);
    }

    #[test]
    fn pod_publishes_resolve_fd_and_proxyd_surfaces() {
        let directory = tempfile::tempdir().unwrap();
        let listener = write_item(
            directory.path(),
            "listener",
            &item_spec(
                r#""start":["/nix/store/fake/bin/app"],"listeners":{"http":{"type":"stream"}}"#,
            ),
        );
        let port = write_item(
            directory.path(),
            "port",
            &item_spec(
                r#""start":["/nix/store/fake/bin/app"],"ports":{"http":{"value":8080,"protocol":"tcp"}}"#,
            ),
        );
        let compose: Compose = serde_json::from_str(
            r#"{
              "cixCompose": 1,
              "name": "publish",
              "network": "pod",
              "children": {
                "fd": {"item": "listener:v1", "bind": {"http": "127.0.0.1:18080"}},
                "tcp": {"item": "port:v1", "bind": {"http": "127.0.0.1:18081"}}
              },
              "publish": {
                "fd": {"child": "fd", "port": "http"},
                "tcp": {"child": "tcp", "port": "http"}
              }
            }"#,
        )
        .unwrap();
        let checked = check_with(
            &compose,
            &Lock::default(),
            &UpdateRequest::None,
            &|reference| {
                Ok(output(
                    if reference == "listener:v1" {
                        &listener
                    } else {
                        &port
                    },
                    "hash",
                ))
            },
        )
        .unwrap();

        assert_eq!(checked.publishes.len(), 2);
        assert!(checked
            .publishes
            .iter()
            .any(|publish| publish.name == "fd" && publish.kind == PublishKind::Listener));
        assert!(checked.publishes.iter().any(|publish| {
            publish.name == "tcp" && publish.kind == PublishKind::Port { target: 8080 }
        }));
    }

    #[test]
    fn compose_refuses_udp_port_publication() {
        let directory = tempfile::tempdir().unwrap();
        let item = write_item(
            directory.path(),
            "dns",
            &item_spec(
                r#""start":["/nix/store/fake/bin/app"],"ports":{"dns":{"value":5353,"protocol":"udp"}}"#,
            ),
        );
        let compose: Compose = serde_json::from_str(
            r#"{
              "cixCompose": 1,
              "name": "publish",
              "network": "pod",
              "children": {
                "dns": {"item": "dns:v1", "bind": {"dns": "127.0.0.1:15353"}}
              },
              "publish": {"dns": {"child": "dns", "port": "dns"}}
            }"#,
        )
        .unwrap();
        let error = check_with(&compose, &Lock::default(), &UpdateRequest::None, &|_| {
            Ok(output(&item, "hash"))
        })
        .unwrap_err()
        .to_string();
        assert!(
            error.contains("UDP port") && error.contains("TCP only"),
            "{error}"
        );
    }
}
