use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result};
use cix_run::{
    capabilities::HostCapabilities,
    closed_root::options_for_unit,
    unit::{
        compile_unit_for_host, RestartPolicy, ShmGroup, StartLimit, UnitCompileOptions, UnitMode,
        UnitNaming,
    },
};
use serde::{Deserialize, Serialize};

use crate::{
    directories::{
        bind_value, collect_shared_directories, manifest_directory, private_service,
        render_shared_directory_unit, shared_group, DirectoryBacking, DirectoryRole,
    },
    directory_segment, instances,
    model::{Restart, DEFAULT_RESTART_WINDOW},
    network::{
        default_leases, filesystem_segment, namespace_name, netns_unit_name, parent_path,
        pod_address, publish_socket_name, render_netns_unit, render_proxy_unit,
        render_shm_holder_unit, render_socket_unit, shm_group_name, shm_holder_name, shm_paths,
        veth_name, PodLease, PublishKind,
    },
    resolve::{CheckResult, CheckedService},
    unit_path,
};

#[derive(Clone, Debug, Deserialize, Serialize, Eq, PartialEq)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Manifest {
    pub name: String,
    pub units: BTreeMap<String, ManifestUnit>,
    pub services: BTreeMap<String, ManifestService>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub pods: BTreeMap<String, ManifestPod>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub network_files: BTreeSet<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub closed_root: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub degradations: Vec<ManifestDegradation>,
}

#[derive(Clone, Debug, Deserialize, Serialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ManifestDegradation {
    pub unit: String,
    pub property: String,
    pub reason: String,
}

#[derive(Clone, Debug, Deserialize, Serialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ManifestUnit {
    pub kind: UnitKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub service: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub scheduled: bool,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, Eq, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum UnitKind {
    Service,
    Timer,
    Edge,
    Socket,
    Netns,
    Proxy,
    Slice,
    Target,
    /// `blue` or `green` of a service with `handover` (CIP-116).
    Instance,
}

fn is_false(value: &bool) -> bool {
    !value
}

#[derive(Clone, Debug, Deserialize, Serialize, Eq, PartialEq)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct ManifestService {
    pub item_service: String,
    pub store_path: String,
    pub nar_hash: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shm: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub directories: Vec<ManifestDirectory>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handover: Option<ManifestHandover>,
    /// For `cix ps --json`; missing in a generation of an older cix.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claims: Option<Vec<String>>,
}

/// `handover` as it applies: `within` is the compose field, or else the item's
/// READINESS time (CIP-116 §3.4).
#[derive(Clone, Debug, Deserialize, Serialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ManifestHandover {
    pub within: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retire: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize, Eq, PartialEq)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct ManifestPod {
    pub unit: String,
    pub namespace: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub address: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub members: BTreeSet<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize, Eq, PartialEq)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct ManifestDirectory {
    pub path: PathBuf,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub role: Option<DirectoryRole>,
    pub backing: DirectoryBackingKind,
    pub host_path: PathBuf,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, Eq, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum DirectoryBackingKind {
    Private,
    Host,
    Shared,
}

#[derive(Clone, Debug)]
pub struct BuiltGeneration {
    pub store_path: PathBuf,
    pub manifest: Manifest,
}

/// What the sandbox of a service leaves open, by the names of `CLAIM`, whether the item
/// claims it or the compose file opens it.
fn opened(service: &crate::resolve::CheckedService) -> Vec<String> {
    let named = [
        ("egress", service.egress),
        ("gpu", service.spec.has_claim("gpu")),
        ("jit", service.spec.has_claim("jit")),
        // In a pod it is the loopback of the pod, never of the host.
        ("loopback", service.loopback && service.pod.is_none()),
    ];
    let devices = service.spec.device_claims();
    named
        .iter()
        .filter(|(_, open)| *open)
        .map(|(name, _)| name.to_string())
        .chain(devices.map(|device| format!("device {}", device.display())))
        .collect()
}

pub fn build_generation(
    checked: &CheckResult,
    compose_path: &Path,
    capabilities: &HostCapabilities,
) -> Result<BuiltGeneration> {
    build_generation_with_closed_root(checked, compose_path, capabilities, false)
}

pub fn build_generation_with_closed_root(
    checked: &CheckResult,
    compose_path: &Path,
    capabilities: &HostCapabilities,
    closed_root: bool,
) -> Result<BuiltGeneration> {
    build_generation_with_leases(
        checked,
        compose_path,
        capabilities,
        closed_root,
        &default_leases(checked),
        Path::new("/etc/resolv.conf"),
    )
}

pub(crate) fn build_generation_with_leases(
    checked: &CheckResult,
    compose_path: &Path,
    capabilities: &HostCapabilities,
    closed_root: bool,
    leases: &BTreeMap<String, PodLease>,
    resolver_source: &Path,
) -> Result<BuiltGeneration> {
    let temporary = tempfile::tempdir().context("creating compose generation workspace")?;
    let generation = temporary
        .path()
        .join(format!("cix-compose-{}-generation", checked.compose.name));
    let manifest = render_generation_with_leases(
        checked,
        compose_path,
        &generation,
        capabilities,
        closed_root,
        leases,
        resolver_source,
    )?;
    let generation_text = generation.to_string_lossy().into_owned();
    let output = cix_common::nix(&["store", "add-path", &generation_text])
        .context("adding compose generation to the Nix store")?;
    let store_path = PathBuf::from(output.trim());
    Ok(BuiltGeneration {
        store_path,
        manifest,
    })
}

pub fn render_generation(
    checked: &CheckResult,
    compose_path: &Path,
    generation: &Path,
    capabilities: &HostCapabilities,
) -> Result<Manifest> {
    render_generation_with_closed_root(checked, compose_path, generation, capabilities, false)
}

pub fn render_generation_with_closed_root(
    checked: &CheckResult,
    compose_path: &Path,
    generation: &Path,
    capabilities: &HostCapabilities,
    closed_root: bool,
) -> Result<Manifest> {
    render_generation_with_leases(
        checked,
        compose_path,
        generation,
        capabilities,
        closed_root,
        &default_leases(checked),
        Path::new("/etc/resolv.conf"),
    )
}

fn render_generation_with_leases(
    checked: &CheckResult,
    compose_path: &Path,
    generation: &Path,
    capabilities: &HostCapabilities,
    closed_root: bool,
    leases: &BTreeMap<String, PodLease>,
    resolver_source: &Path,
) -> Result<Manifest> {
    let units_dir = generation.join("units");
    let sysusers_dir = generation.join("sysusers.d");
    let network_dir = generation.join("network");
    fs::create_dir_all(&units_dir)?;
    fs::create_dir_all(&sysusers_dir)?;
    fs::create_dir_all(&network_dir)?;
    let _ = compose_path;
    write_json(&generation.join("compose.json"), &checked.compose)?;
    write_json(&generation.join("cix.lock"), &checked.lock)?;

    let rendered = render_units(checked, capabilities, closed_root, leases, resolver_source)?;
    for (name, text) in &rendered.units {
        fs::write(units_dir.join(name), text)
            .with_context(|| format!("writing generated unit {name}"))?;
    }
    fs::write(
        sysusers_dir.join(format!("cix-{}.conf", checked.compose.name)),
        rendered.sysusers,
    )?;
    for (name, text) in &rendered.network_files {
        fs::write(network_dir.join(name), text)
            .with_context(|| format!("writing generated networkd fragment {name}"))?;
    }
    write_json(&generation.join("manifest.json"), &rendered.manifest)?;
    Ok(rendered.manifest)
}

struct Rendered {
    units: BTreeMap<String, String>,
    network_files: BTreeMap<String, String>,
    sysusers: String,
    manifest: Manifest,
}

fn render_units(
    checked: &CheckResult,
    capabilities: &HostCapabilities,
    closed_root: bool,
    leases: &BTreeMap<String, PodLease>,
    resolver_source: &Path,
) -> Result<Rendered> {
    let composite = &checked.compose.name;
    let target = format!("cix-{composite}.target");
    let prefix = format!("cix-{composite}");
    let mut units = BTreeMap::new();
    let mut manifest_units = BTreeMap::new();
    let mut network_files = BTreeMap::new();
    let mut service_edges: BTreeMap<&str, Vec<EdgeClaim>> = BTreeMap::new();
    let mut sysusers = String::new();
    let mut target_wants = BTreeSet::new();
    let mut target_after = BTreeSet::new();
    let mut degradations = Vec::new();
    let shared = collect_shared_directories(checked);
    let mut manifest_pods = BTreeMap::new();

    if checked.pods.values().any(|pod| pod.egress) {
        let bridge_fragment = format!("80-{prefix}-cix0");
        network_files.insert(
            format!("{bridge_fragment}.netdev"),
            "[NetDev]\nName=cix0\nKind=bridge\n".into(),
        );
        network_files.insert(
            format!("{bridge_fragment}.network"),
            "[Match]\nName=cix0\n\n[Network]\nAddress=10.231.0.1/16\nIPMasquerade=ipv4\nIPv4Forwarding=yes\nLinkLocalAddressing=no\nConfigureWithoutCarrier=yes\n".into(),
        );
    }
    for (pod_path, pod) in &checked.pods {
        let namespace = namespace_name(composite, pod_path);
        let unit = netns_unit_name(composite, pod_path);
        let members = checked
            .services
            .iter()
            .filter(|(_, service)| service.pod.as_deref() == Some(pod_path.as_str()))
            .map(|(service, _)| service_unit_name(composite, service))
            .collect::<Vec<_>>();
        let lease = pod
            .egress
            .then(|| {
                leases
                    .get(pod_path)
                    .copied()
                    .context("missing egress IPAM lease")
            })
            .transpose()?;
        if lease.is_some() {
            let host_link = veth_name(composite, pod_path, 'h');
            network_files.insert(
                format!("80-{host_link}.network"),
                format!(
                    "[Match]\nName={host_link}\n\n[Network]\nBridge=cix0\nLinkLocalAddressing=no\n"
                ),
            );
        }
        units.insert(
            unit.clone(),
            render_netns_unit(pod_path, &namespace, &target, &members, lease, composite),
        );
        manifest_units.insert(
            unit.clone(),
            ManifestUnit {
                kind: UnitKind::Netns,
                service: None,
                scheduled: false,
            },
        );
        target_wants.insert(unit.clone());
        target_after.insert(unit.clone());
        manifest_pods.insert(
            pod_path.clone(),
            ManifestPod {
                unit,
                namespace,
                address: lease.map(|lease| pod_address(lease).to_string()),
                members: members.into_iter().collect(),
            },
        );
    }

    for (name, shared) in &shared {
        let unit = format!("{prefix}-shared-{}.service", unit_path(name));
        let group = shared_group(composite, name);
        sysusers.push_str(&format!("g {group} - -\n"));
        units.insert(
            unit.clone(),
            render_shared_directory_unit(name, &target, &shared.host_path, &group, &shared.members),
        );
        manifest_units.insert(
            unit.clone(),
            ManifestUnit {
                kind: UnitKind::Edge,
                service: None,
                scheduled: false,
            },
        );
        target_wants.insert(unit.clone());
        target_after.insert(unit);
    }

    let mut shm_groups: BTreeMap<&str, (Option<&str>, Vec<String>)> = BTreeMap::new();
    for (service_name, service) in &checked.services {
        if let Some(group) = &service.shm_group {
            let entry = shm_groups.entry(group).or_default();
            entry.0 = entry.0.or(service
                .declaration
                .shm
                .as_ref()
                .and_then(|shm| shm.size.as_deref()));
            entry.1.push(service_unit_name(composite, service_name));
        }
    }
    for (group, (size, members)) in &shm_groups {
        let unit = shm_holder_name(composite, group);
        sysusers.push_str(&format!("g {} - -\n", shm_group_name(composite, group)));
        units.insert(
            unit.clone(),
            render_shm_holder_unit(composite, group, &target, *size, members),
        );
        manifest_units.insert(
            unit.clone(),
            ManifestUnit {
                kind: UnitKind::Edge,
                service: None,
                scheduled: false,
            },
        );
        target_wants.insert(unit.clone());
        target_after.insert(unit);
    }

    for (edge_name, edge) in &checked.edges {
        let edge_unit = format!("{prefix}-edge-{}.service", unit_path(edge_name));
        let runtime = format!("{prefix}-edge-{}", filesystem_segment(edge_name));
        let group = edge_group(composite, edge_name);
        sysusers.push_str(&format!("g {group} - -\n"));
        let members = std::iter::once(edge.producer.child.as_str())
            .chain(edge.consumers.keys().map(String::as_str))
            .flat_map(|service| running_units(composite, checked, service))
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect::<Vec<_>>();
        units.insert(
            edge_unit.clone(),
            render_edge_unit(edge_name, &target, &runtime, &group, &members),
        );
        manifest_units.insert(
            edge_unit.clone(),
            ManifestUnit {
                kind: UnitKind::Edge,
                service: None,
                scheduled: false,
            },
        );
        target_wants.insert(edge_unit.clone());
        target_after.insert(edge_unit.clone());

        service_edges
            .entry(&edge.producer.child)
            .or_default()
            .push(EdgeClaim {
                unit: edge_unit.clone(),
                dependency: Vec::new(),
                group: group.clone(),
                source: format!("/run/{runtime}"),
                destination: edge.producer.path.display().to_string(),
            });
        for (consumer, config) in &edge.consumers {
            service_edges.entry(consumer).or_default().push(EdgeClaim {
                unit: edge_unit.clone(),
                dependency: running_units(composite, checked, &edge.producer.child),
                group: group.clone(),
                source: format!("/run/{runtime}"),
                destination: config
                    .path
                    .as_deref()
                    .unwrap_or(&edge.producer.path)
                    .display()
                    .to_string(),
            });
        }
    }

    let mut manifest_services = BTreeMap::new();
    for (service_name, checked_service) in &checked.services {
        let service_unit = service_unit_name(composite, service_name);
        let declaration = &checked_service.declaration;
        let service_slice = service_slice_name(composite, service_name);
        let service_segment = unit_path(service_name);
        let claims = service_edges
            .get(service_name.as_str())
            .cloned()
            .unwrap_or_default();
        let mut extra_properties = Vec::new();
        let mut unit_properties = Vec::new();
        let pod_unit = checked_service
            .pod
            .as_ref()
            .map(|pod| netns_unit_name(composite, pod));
        let network_namespace = checked_service
            .pod
            .as_ref()
            .map(|pod| PathBuf::from(format!("/run/netns/{}", namespace_name(composite, pod))));
        if checked_service.pod.is_some() && checked_service.egress && !closed_root {
            extra_properties.push((
                "BindReadOnlyPaths".into(),
                format!("{}:/etc/resolv.conf", resolver_source.display()),
            ));
        }
        if checked.compose.log_namespace {
            extra_properties.push(("LogNamespace".into(), format!("cix-{composite}")));
        }
        for (secret_name, source) in &checked_service.secrets {
            let path = source
                .file
                .as_ref()
                .or(source.encrypted.as_ref())
                .expect("validated source");
            extra_properties.push((
                if source.encrypted.is_some() {
                    "LoadCredentialEncrypted".into()
                } else {
                    "LoadCredential".into()
                },
                format!("{secret_name}:{}", path.display()),
            ));
        }
        let directory_groups = checked_service
            .directories
            .iter()
            .filter_map(|claim| match &claim.backing {
                DirectoryBacking::Shared { name } => Some(shared_group(composite, name)),
                _ => None,
            })
            .chain(
                checked_service
                    .shm_group
                    .iter()
                    .map(|group| shm_group_name(composite, group)),
            )
            .collect::<BTreeSet<_>>();
        if let Some(group) = &checked_service.shm_group {
            let holder = shm_holder_name(composite, group);
            unit_properties.push(("Requires".into(), holder.clone()));
            unit_properties.push(("After".into(), holder));
        }
        if !claims.is_empty() || !directory_groups.is_empty() {
            extra_properties.push((
                "SupplementaryGroups".into(),
                claims
                    .iter()
                    .map(|claim| claim.group.as_str())
                    .chain(directory_groups.iter().map(String::as_str))
                    .collect::<BTreeSet<_>>()
                    .into_iter()
                    .collect::<Vec<_>>()
                    .join(" "),
            ));
            extra_properties.push((
                "UMask".into(),
                if directory_groups.is_empty() {
                    "0007"
                } else {
                    "0002"
                }
                .into(),
            ));
            for claim in &claims {
                extra_properties.push((
                    "BindPaths".into(),
                    format!("{}:{}:rbind", claim.source, claim.destination),
                ));
            }
        }
        for claim in &checked_service.directories {
            match &claim.backing {
                DirectoryBacking::Private => {}
                DirectoryBacking::Host { path, idmap } => {
                    let value = bind_value(path, &claim.path, *idmap);
                    extra_properties.push((
                        if claim.writable {
                            "BindPaths"
                        } else {
                            "BindReadOnlyPaths"
                        }
                        .into(),
                        value,
                    ));
                    unit_properties.push(("RequiresMountsFor".into(), path.display().to_string()));
                }
                DirectoryBacking::Shared { name } => {
                    let shared = &shared[name];
                    extra_properties.push((
                        "BindPaths".into(),
                        bind_value(&shared.host_path, &claim.path, false),
                    ));
                    let unit = format!("{prefix}-shared-{}.service", unit_path(name));
                    unit_properties.push(("Requires".into(), unit.clone()));
                    unit_properties.push(("After".into(), unit));
                }
            }
        }
        let sockets = checked_service
            .config
            .listeners
            .keys()
            .map(|listener| format!("{prefix}-{service_segment}-{listener}.socket"))
            .chain(
                checked
                    .publishes
                    .iter()
                    .filter(|published| {
                        published.service == *service_name
                            && published.kind == PublishKind::Listener
                    })
                    .map(|published| publish_socket_name(composite, published)),
            )
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect::<Vec<_>>();
        if !sockets.is_empty() {
            extra_properties.push(("Sockets".into(), sockets.join(" ")));
        }
        let mut compiled_service =
            private_service(&checked_service.spec, &checked_service.directories);
        if checked_service.pod.is_some() {
            compiled_service.network = Some(cix_manifest::Network::Host);
        }
        compiled_service
            .claims
            .retain(|claim| !matches!(claim, cix_manifest::Claim::Named(name) if name == "egress"));
        compiled_service.egress = false;
        if checked_service.egress {
            compiled_service
                .claims
                .push(cix_manifest::Claim::Named("egress".into()));
        }
        if checked_service.loopback && !checked_service.spec.has_claim("loopback") {
            compiled_service
                .claims
                .push(cix_manifest::Claim::Named("loopback".into()));
        }
        if let Some(size) = declaration.shm.as_ref().and_then(|shm| shm.size.as_ref()) {
            compiled_service.shm = Some(size.clone());
        }
        if let Some(stop_timeout) = &declaration.stop_timeout {
            extra_properties.push(("TimeoutStopSec".into(), stop_timeout.clone()));
        }
        if let Some(limits) = &declaration.limits {
            extra_properties.extend(limits.properties());
        }
        if let Some(identity) = &declaration.identity {
            extra_properties.extend([
                ("DynamicUser".into(), "no".into()),
                ("User".into(), identity.clone()),
                ("Group".into(), identity.clone()),
            ]);
        }
        if let Some(run_paths) = &mut compiled_service.dirs.run {
            run_paths.retain(|path| {
                !claims
                    .iter()
                    .any(|claim| Path::new(&claim.destination) == path)
            });
        }
        // An instance of a service in a closed root has a closed root of its own, named
        // after its own unit, so that the other can start or stop next to it.
        let compile = |unit: &str, own: Vec<(String, String)>| {
            compile_unit_for_host(
                &checked_service.store_path,
                &directory_segment(service_name),
                &compiled_service,
                &checked_service.config,
                UnitMode::System,
                &UnitCompileOptions {
                    naming: UnitNaming {
                        unit: unit.to_owned(),
                        slice: service_slice.clone(),
                        target: target.clone(),
                        directory_prefix: prefix.clone(),
                    },
                    extra_properties: extra_properties.iter().cloned().chain(own).collect(),
                    unit_properties: Vec::new(),
                    log_fields: vec![
                        ("CIX_COMPOSITE".into(), composite.clone()),
                        ("CIX_SERVICE".into(), service_name.clone()),
                    ],
                    probe_binary: None,
                    restart: restart_policy(checked_service),
                    resolver_source: network_namespace
                        .is_none()
                        .then(|| resolver_source.to_owned()),
                    network_namespace: network_namespace.clone(),
                    shm_group: checked_service.shm_group.as_ref().map(|group| {
                        let (directory, ipc_namespace) = shm_paths(composite, group);
                        ShmGroup {
                            directory,
                            ipc_namespace,
                        }
                    }),
                    closed_root: closed_root
                        .then(|| {
                            let options = options_for_unit(unit, false)?;
                            Ok::<_, anyhow::Error>(
                                if checked_service.pod.is_some() && checked_service.egress {
                                    options.with_resolver_source(resolver_source)
                                } else {
                                    options
                                },
                            )
                        })
                        .transpose()?,
                },
                capabilities,
            )
            .with_context(|| format!("compiling children.{service_name}"))
        };
        let compiled = compile(&service_unit, Vec::new())?;
        degradations.extend(
            compiled
                .degradations
                .iter()
                .map(|degradation| ManifestDegradation {
                    unit: service_unit.clone(),
                    property: degradation.property.clone(),
                    reason: degradation.reason.clone(),
                }),
        );
        let requires = claims
            .iter()
            .map(|claim| claim.unit.clone())
            .chain(sockets.iter().cloned())
            .chain(pod_unit.iter().cloned())
            .chain(
                unit_properties
                    .iter()
                    .filter_map(|(name, value)| (name == "Requires").then_some(value.clone())),
            )
            .collect::<BTreeSet<_>>();
        let after = requires
            .iter()
            .cloned()
            .chain(
                claims
                    .iter()
                    .flat_map(|claim| claim.dependency.iter().cloned()),
            )
            .chain(
                unit_properties
                    .iter()
                    .filter_map(|(name, value)| (name == "After").then_some(value.clone())),
            )
            .collect::<BTreeSet<_>>();
        let unit_properties = unit_properties
            .into_iter()
            .filter(|(name, _)| name != "Requires" && name != "After")
            .collect::<Vec<_>>();
        let text =
            add_unit_dependencies(&compiled.text, &target, &requires, &after, &unit_properties);
        if declaration.handover.is_some() {
            for instance in instances::INSTANCES {
                let unit = instances::unit_name(&service_unit, instance);
                // Compiled under its own name: in a closed root it gets a root of its own.
                let own = instances::unit_properties(composite, service_name, instance)?;
                let text = add_unit_dependencies(
                    &compile(&unit, own)?.text,
                    &target,
                    &requires,
                    &after,
                    &unit_properties,
                );
                units.insert(
                    unit.clone(),
                    instances::render(
                        &text,
                        &format!("{prefix}-{}", directory_segment(service_name)),
                        instance,
                    ),
                );
                // A start of the composite's target starts the service again; the
                // condition of each instance lets only the target and a candidate run.
                target_wants.insert(unit.clone());
                manifest_units.insert(
                    unit,
                    ManifestUnit {
                        kind: UnitKind::Instance,
                        service: Some(service_name.clone()),
                        scheduled: false,
                    },
                );
            }
        } else {
            units.insert(service_unit.clone(), text);
            manifest_units.insert(
                service_unit.clone(),
                ManifestUnit {
                    kind: UnitKind::Service,
                    service: Some(service_name.clone()),
                    scheduled: declaration.schedule.is_some(),
                },
            );
        }
        // Instances are wanted above, and their units have no timer.
        if declaration.handover.is_none() {
            if let Some(schedule) = declaration.schedule.as_deref() {
                let timer = format!("{prefix}-{service_segment}.timer");
                units.insert(
                    timer.clone(),
                    render_timer_unit(
                        service_name,
                        &service_unit,
                        &target,
                        schedule,
                        declaration.persistent,
                        declaration.jitter.as_deref(),
                    ),
                );
                manifest_units.insert(
                    timer.clone(),
                    ManifestUnit {
                        kind: UnitKind::Timer,
                        service: Some(service_name.clone()),
                        scheduled: false,
                    },
                );
                target_wants.insert(timer);
            } else {
                target_wants.insert(service_unit.clone());
            }
        }

        for (listener, address) in &checked_service.config.listeners {
            let socket = format!("{prefix}-{service_segment}-{listener}.socket");
            units.insert(
                socket.clone(),
                render_socket_unit(listener, &service_unit, &target, address),
            );
            manifest_units.insert(
                socket.clone(),
                ManifestUnit {
                    kind: UnitKind::Socket,
                    service: Some(service_name.clone()),
                    scheduled: false,
                },
            );
            target_wants.insert(socket);
        }
        let locked = &checked.lock.paths[service_name];
        manifest_services.insert(
            service_name.clone(),
            ManifestService {
                item_service: checked_service.item_service.clone(),
                store_path: locked.store_path.clone(),
                nar_hash: locked.nar_hash.clone(),
                shm: compiled_service.shm,
                directories: checked_service
                    .directories
                    .iter()
                    .map(|claim| manifest_directory(composite, service_name, claim))
                    .collect(),
                claims: Some(opened(checked_service)),
                handover: declaration
                    .handover
                    .as_ref()
                    .map(|handover| ManifestHandover {
                        within: handover.within.clone().unwrap_or_else(|| {
                            checked_service
                                .spec
                                .readiness
                                .as_ref()
                                .expect("check refuses handover without READINESS")
                                .timeout
                                .clone()
                        }),
                        retire: handover.retire.clone(),
                    }),
            },
        );
    }

    for published in &checked.publishes {
        let socket = publish_socket_name(composite, published);
        let service = service_unit_name(composite, &published.service);
        match published.kind {
            PublishKind::Listener => {
                units.insert(
                    socket.clone(),
                    render_socket_unit(&published.surface, &service, &target, &published.address),
                );
            }
            PublishKind::Port { target: port } => {
                let proxy = format!(
                    "{prefix}-publish-{}-proxy.service",
                    unit_path(&published.name)
                );
                let netns = netns_unit_name(composite, &published.pod);
                let namespace = namespace_name(composite, &published.pod);
                units.insert(
                    socket.clone(),
                    render_socket_unit(&published.surface, &proxy, &target, &published.address),
                );
                units.insert(
                    proxy.clone(),
                    render_proxy_unit(
                        &published.name,
                        &socket,
                        &netns,
                        &namespace,
                        &target,
                        &group_slice_name(composite, parent_path(&published.service)),
                        port,
                    ),
                );
                manifest_units.insert(
                    proxy,
                    ManifestUnit {
                        kind: UnitKind::Proxy,
                        service: Some(published.service.clone()),
                        scheduled: false,
                    },
                );
            }
        }
        manifest_units.insert(
            socket.clone(),
            ManifestUnit {
                kind: UnitKind::Socket,
                service: Some(published.service.clone()),
                scheduled: false,
            },
        );
        target_wants.insert(socket);
    }

    for group_path in &checked.groups {
        let group_slice = group_slice_name(composite, group_path);
        let description = if group_path.is_empty() {
            composite.as_str()
        } else {
            group_path.as_str()
        };
        units.insert(
            group_slice.clone(),
            format!("[Unit]\nDescription=cix compose slice: {description}\n"),
        );
        manifest_units.insert(
            group_slice,
            ManifestUnit {
                kind: UnitKind::Slice,
                service: None,
                scheduled: false,
            },
        );
    }
    units.insert(
        target.clone(),
        render_target(composite, &target_wants, &target_after),
    );
    manifest_units.insert(
        target,
        ManifestUnit {
            kind: UnitKind::Target,
            service: None,
            scheduled: false,
        },
    );

    Ok(Rendered {
        units,
        network_files: network_files.clone(),
        sysusers,
        manifest: Manifest {
            name: composite.clone(),
            units: manifest_units,
            services: manifest_services,
            pods: manifest_pods,
            network_files: network_files.keys().cloned().collect(),
            closed_root,
            degradations,
        },
    })
}

#[derive(Clone)]
struct EdgeClaim {
    unit: String,
    dependency: Vec<String>,
    group: String,
    source: String,
    destination: String,
}

fn edge_group(composite: &str, edge: &str) -> String {
    let mut hash = 0xcbf29ce484222325_u64;
    for byte in composite
        .bytes()
        .chain(std::iter::once(0))
        .chain(edge.bytes())
    {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    format!("cix-e-{hash:016x}")
}

fn render_edge_unit(
    edge: &str,
    target: &str,
    runtime: &str,
    group: &str,
    members: &[String],
) -> String {
    format!(
        "[Unit]\nDescription=cix compose Unix edge: {edge}\nPartOf={target}\nBefore={}\n\n[Service]\nType=oneshot\nSlice={}.slice\nExecStart=/bin/sh -c true\nRemainAfterExit=yes\nGroup={group}\nRuntimeDirectory={runtime}\nRuntimeDirectoryMode=2770\nUMask=0007\n",
        members.join(" "),
        target.trim_end_matches(".target")
    )
}

fn restart_policy(service: &CheckedService) -> Option<RestartPolicy> {
    if service.kind == cix_manifest::ManifestKind::App {
        return None;
    }
    let mut policy = RestartPolicy::default();
    let tuning = match &service.declaration.restart {
        Some(Restart::Off) => return None,
        None => return Some(policy),
        Some(Restart::On(tuning)) => tuning,
    };
    if let Some(delay) = &tuning.delay {
        // The delay grows to at least a minute, and never shrinks below the first one.
        let longer = cix_manifest::parse_duration(delay).ok()
            > cix_manifest::parse_duration(&policy.max_delay).ok();
        if longer {
            policy.max_delay = delay.clone();
        }
        policy.delay = delay.clone();
    }
    policy.limit = tuning.burst.map(|burst| StartLimit {
        burst,
        window: tuning
            .window
            .clone()
            .unwrap_or_else(|| DEFAULT_RESTART_WINDOW.into()),
    });
    Some(policy)
}

fn render_timer_unit(
    service_name: &str,
    service: &str,
    target: &str,
    schedule: &str,
    persistent: Option<bool>,
    jitter: Option<&str>,
) -> String {
    let mut text = format!(
        "[Unit]\nDescription=cix compose schedule: {service_name}\nPartOf={target}\n\n[Timer]\nOnCalendar={schedule}\nUnit={service}\n"
    );
    if let Some(persistent) = persistent {
        text.push_str(&format!("Persistent={persistent}\n"));
    }
    if let Some(jitter) = jitter {
        text.push_str(&format!("RandomizedDelaySec={jitter}\n"));
    }
    text
}

fn add_unit_dependencies(
    text: &str,
    target: &str,
    requires: &BTreeSet<String>,
    after: &BTreeSet<String>,
    extra: &[(String, String)],
) -> String {
    let mut properties = format!("PartOf={target}\n");
    if !requires.is_empty() {
        let requires = requires.iter().cloned().collect::<Vec<_>>().join(" ");
        properties.push_str(&format!("Requires={requires}\n"));
    }
    if !after.is_empty() {
        let after = after.iter().cloned().collect::<Vec<_>>().join(" ");
        properties.push_str(&format!("After={after}\n"));
    }
    for (name, value) in extra {
        properties.push_str(&format!("{name}={value}\n"));
    }
    text.replacen(
        "\n\n[Service]\n",
        &format!("\n{properties}\n[Service]\n"),
        1,
    )
}

/// The units that run `service`: its instances with handover, else its service unit.
fn running_units(composite: &str, checked: &CheckResult, service: &str) -> Vec<String> {
    let unit = service_unit_name(composite, service);
    if checked
        .services
        .get(service)
        .is_some_and(|service| service.declaration.handover.is_some())
    {
        instances::INSTANCES
            .iter()
            .map(|instance| instances::unit_name(&unit, instance))
            .collect()
    } else {
        vec![unit]
    }
}

fn service_unit_name(composite: &str, path: &str) -> String {
    format!("cix-{composite}-{}.service", unit_path(path))
}

fn group_slice_name(composite: &str, path: &str) -> String {
    if path.is_empty() {
        format!("cix-{composite}.slice")
    } else {
        format!("cix-{composite}-{}.slice", unit_path(path))
    }
}

fn service_slice_name(composite: &str, path: &str) -> String {
    let parent = path
        .rsplit_once('/')
        .map(|(parent, _)| parent)
        .unwrap_or("");
    group_slice_name(composite, parent)
}

fn render_target(composite: &str, wants: &BTreeSet<String>, after: &BTreeSet<String>) -> String {
    let mut text = format!("[Unit]\nDescription=cix compose target: {composite}\n");
    if !wants.is_empty() {
        text.push_str(&format!(
            "Wants={}\n",
            wants.iter().cloned().collect::<Vec<_>>().join(" ")
        ));
    }
    if !after.is_empty() {
        text.push_str(&format!(
            "After={}\n",
            after.iter().cloned().collect::<Vec<_>>().join(" ")
        ));
    }
    text
}

fn write_json<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    let mut contents = serde_json::to_vec_pretty(value)?;
    contents.push(b'\n');
    fs::write(path, contents).with_context(|| format!("writing {}", path.display()))
}

#[cfg(test)]
mod tests;
