use std::fs;

use cix_run::{config::ResolvedConfig, spec::Spec};

use super::*;
use crate::{
    directories::{DirectoryClaim, DirectoryRole},
    model::{
        Child, Compose, ComposeService, Edge, Lock, LockedService, Producer, Shm, UpdatePolicy,
    },
};

/// Compares with tests/fixtures/`name`; `CIX_BLESS=1` rewrites the fixture instead.
fn assert_golden(actual: &str, name: &str) {
    // In a test the cix that the units name is the test itself.
    let this = std::env::current_exe().unwrap();
    let actual = actual.replace(this.to_str().unwrap(), "/cix");
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name);
    if std::env::var_os("CIX_BLESS").is_some() {
        fs::write(&path, actual).unwrap();
        return;
    }
    let expected = fs::read_to_string(&path).unwrap();
    assert_eq!(
        actual, expected,
        "golden {name} differs; rerun with CIX_BLESS=1 to accept"
    );
}

fn fixture() -> (tempfile::TempDir, CheckResult, PathBuf) {
    let directory = tempfile::tempdir().unwrap();
    let compose_path = directory.path().join("compose.json");
    fs::write(&compose_path, b"{\"cixCompose\":1}\n").unwrap();
    let spec = Spec::from_slice(
        br#"{
            "cixManifest": 0,
                    "start": ["/nix/store/00000000000000000000000000000000-app/bin/app"],
                    "listeners": {"http": {"type": "stream"}},
                    "dirs": {"run": ["/run/app"]}
        }"#,
    )
    .unwrap();
    let web_service = spec.select_service(None).unwrap().1.clone();
    let mut worker_service = web_service.clone();
    worker_service.dirs.state.push("/var/lib/app".into());
    let web_config =
        ResolvedConfig::resolve(&web_service, &[], &["http=127.0.0.1:8080".into()]).unwrap();
    let worker_config =
        ResolvedConfig::resolve(&worker_service, &[], &["http=127.0.0.1:8081".into()]).unwrap();
    let web_declaration = ComposeService {
        item: "web:v1".into(),
        update: UpdatePolicy::Pin,
        env: BTreeMap::new(),
        bind: BTreeMap::new(),
        dirs: BTreeMap::new(),
        identity: None,
        schedule: None,
        persistent: None,
        jitter: None,
        shm: None,
        stop_timeout: None,
        egress: None,
        loopback: None,
        restart: None,
        limits: None,
        handover: None,
    };
    let worker_declaration = ComposeService {
        item: "worker:v1".into(),
        update: UpdatePolicy::Pin,
        env: BTreeMap::new(),
        bind: BTreeMap::new(),
        dirs: BTreeMap::new(),
        identity: None,
        schedule: None,
        persistent: None,
        jitter: None,
        shm: None,
        stop_timeout: None,
        egress: None,
        loopback: None,
        restart: None,
        limits: None,
        handover: None,
    };
    let edges = BTreeMap::from([(
        "shared".into(),
        Edge {
            producer: Producer {
                child: "worker".into(),
                path: "/run/app".into(),
            },
            consumers: BTreeMap::from([("web".into(), Default::default())]),
        },
    )]);
    let compose = Compose {
        cix_compose: 1,
        name: "stack".into(),
        children: BTreeMap::from([
            ("web".into(), Child::Item(web_declaration.clone())),
            ("worker".into(), Child::Item(worker_declaration.clone())),
        ]),
        log_namespace: false,
        secrets: BTreeMap::new(),
        edges: edges.clone(),
        network: None,
        publish: BTreeMap::new(),
    };
    let lock = Lock {
        paths: BTreeMap::from([
            (
                "web".into(),
                LockedService {
                    reference: "web:v1".into(),
                    store_path: "/nix/store/00000000000000000000000000000000-web".into(),
                    nar_hash: "sha256-web".into(),
                },
            ),
            (
                "worker".into(),
                LockedService {
                    reference: "worker:v1".into(),
                    store_path: "/nix/store/11111111111111111111111111111111-worker".into(),
                    nar_hash: "sha256-worker".into(),
                },
            ),
        ]),
    };
    let checked = CheckResult {
        compose,
        lock,
        warnings: Vec::new(),
        edges,
        groups: BTreeSet::from([String::new()]),
        pods: BTreeMap::new(),
        publishes: Vec::new(),
        services: BTreeMap::from([
            (
                "web".into(),
                CheckedService {
                    store_path: "/nix/store/00000000000000000000000000000000-web".into(),
                    item_service: "app".into(),
                    spec: web_service,
                    config: web_config,
                    directories: vec![DirectoryClaim {
                        path: "/run/app".into(),
                        declared_role: Some(DirectoryRole::Run),
                        role: Some(DirectoryRole::Run),
                        writable: true,
                        backing: DirectoryBacking::Private,
                    }],
                    secrets: BTreeMap::new(),
                    declaration: web_declaration,
                    pod: None,
                    egress: false,
                    loopback: false,
                    kind: cix_manifest::ManifestKind::Service,
                    shm_group: None,
                },
            ),
            (
                "worker".into(),
                CheckedService {
                    store_path: "/nix/store/11111111111111111111111111111111-worker".into(),
                    item_service: "app".into(),
                    spec: worker_service,
                    config: worker_config,
                    directories: vec![
                        DirectoryClaim {
                            path: "/run/app".into(),
                            declared_role: Some(DirectoryRole::Run),
                            role: Some(DirectoryRole::Run),
                            writable: true,
                            backing: DirectoryBacking::Private,
                        },
                        DirectoryClaim {
                            path: "/var/lib/app".into(),
                            declared_role: Some(DirectoryRole::State),
                            role: Some(DirectoryRole::State),
                            writable: true,
                            backing: DirectoryBacking::Private,
                        },
                    ],
                    secrets: BTreeMap::new(),
                    declaration: worker_declaration,
                    pod: None,
                    egress: false,
                    loopback: false,
                    kind: cix_manifest::ManifestKind::Service,
                    shm_group: None,
                },
            ),
        ]),
    };
    (directory, checked, compose_path)
}

#[test]
fn small_composite_units_match_golden_files() {
    let (directory, checked, compose_path) = fixture();
    let generation = directory.path().join("generation");
    let manifest = render_generation(
        &checked,
        &compose_path,
        &generation,
        &HostCapabilities::all_supported(),
    )
    .unwrap();
    assert!(manifest.pods.is_empty());
    assert!(manifest.network_files.is_empty());
    for name in [
        "cix-stack-web.service",
        "cix-stack-edge-shared.service",
        "cix-stack-web-http.socket",
        "cix-stack.target",
    ] {
        let actual = fs::read_to_string(generation.join("units").join(name)).unwrap();
        assert_golden(&actual, name);
    }
    let web = fs::read_to_string(generation.join("units/cix-stack-web.service")).unwrap();
    assert!(!web.contains("RuntimeDirectory=cix-stack"));
    assert!(!web.contains("NetworkNamespacePath="));
}

#[test]
fn edge_runtime_paths_do_not_reuse_systemd_unit_escaping() {
    let (directory, mut checked, compose_path) = fixture();
    let edge = checked.edges.remove("shared").unwrap();
    checked.edges.insert("cross-boundary".into(), edge);
    let generation = directory.path().join("hyphenated-edge-generation");
    render_generation(
        &checked,
        &compose_path,
        &generation,
        &HostCapabilities::all_supported(),
    )
    .unwrap();

    let owner =
        fs::read_to_string(generation.join(r"units/cix-stack-edge-cross\x2dboundary.service"))
            .unwrap();
    assert!(
        owner.contains("RuntimeDirectory=cix-stack-edge-cross_2dboundary"),
        "{owner}"
    );
    let web = fs::read_to_string(generation.join("units/cix-stack-web.service")).unwrap();
    assert!(
        web.contains("BindPaths=/run/cix-stack-edge-cross_2dboundary:/run/app:rbind"),
        "{web}"
    );
}

#[test]
fn namespace_paths_do_not_reuse_systemd_unit_escaping() {
    assert_ne!(
        namespace_name("stack", "a-b"),
        namespace_name("stack", "a/b")
    );
    assert_eq!(
        netns_unit_name("stack", "a-b"),
        r"cix-stack-a\x2db-netns.service"
    );
    assert_eq!(namespace_name("stack", "a-b"), "cix-stack-a_2db-netns");
}

#[test]
fn two_level_paths_name_units_and_nested_slice_snapshot() {
    let (directory, mut checked, compose_path) = fixture();
    let web = checked.services.remove("web").unwrap();
    checked.services.insert("tier/web".into(), web);
    let locked = checked.lock.paths.remove("web").unwrap();
    checked.lock.paths.insert("tier/web".into(), locked);
    checked.groups.insert("tier".into());
    checked.edges.clear();
    let generation = directory.path().join("nested-generation");
    let manifest = render_generation(
        &checked,
        &compose_path,
        &generation,
        &HostCapabilities::all_supported(),
    )
    .unwrap();

    let unit_name = "cix-stack-tier-web.service";
    let unit = fs::read_to_string(generation.join("units").join(unit_name)).unwrap();
    assert!(unit.contains("Slice=cix-stack-tier.slice"), "{unit}");
    assert!(unit.contains("CIX_SERVICE=tier/web"), "{unit}");
    assert!(manifest.units.contains_key(unit_name));
    assert!(manifest.units.contains_key("cix-stack.slice"));
    assert!(manifest.units.contains_key("cix-stack-tier.slice"));
    let slice = fs::read_to_string(generation.join("units/cix-stack-tier.slice")).unwrap();
    let expected = fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/cix-stack-tier.slice"),
    )
    .unwrap();
    assert_eq!(slice, expected);
}

#[test]
fn closed_root_generation_marks_manifest_and_seals_each_service() {
    let (directory, checked, compose_path) = fixture();
    let generation = directory.path().join("closed-root-generation");
    let manifest = render_generation(
        &checked,
        &compose_path,
        &generation,
        &HostCapabilities::all_supported(),
    )
    .unwrap();
    assert!(manifest.closed_root);
    for service in ["web", "worker"] {
        let unit_name = format!("cix-stack-{service}.service");
        let unit = fs::read_to_string(generation.join("units").join(&unit_name)).unwrap();
        assert!(
            unit.contains(&format!("RootDirectory=/run/cix/closed-roots/{unit_name}")),
            "{unit}"
        );
        assert!(unit.contains("MountAPIVFS=yes"), "{unit}");
        assert!(unit.contains("BindReadOnlyPaths=/nix/store"), "{unit}");
        assert!(unit.contains("/nss/passwd:/etc/passwd"), "{unit}");
        assert!(unit.contains("PrivateUsers=yes"), "{unit}");
    }
}

#[test]
fn closed_root_instances_have_a_root_each_and_the_user_of_the_service() {
    let (directory, mut checked, compose_path) = fixture();
    checked
        .services
        .get_mut("web")
        .unwrap()
        .declaration
        .handover = Some(Box::new(crate::model::Handover {
        within: Some("30s".into()),
        retire: None,
    }));
    let generation = directory.path().join("closed-root-generation");
    render_generation(
        &checked,
        &compose_path,
        &generation,
        &HostCapabilities::all_supported(),
    )
    .unwrap();
    let nss = |unit: &str| {
        unit.lines()
            .find_map(|line| line.strip_prefix("RuntimeDirectory=cix-nss-"))
            .unwrap()
            .to_owned()
    };
    let mut roots = Vec::new();
    for instance in ["blue", "green"] {
        let unit_name = format!("cix-stack-web@{instance}.service");
        let unit = fs::read_to_string(generation.join("units").join(&unit_name)).unwrap();
        assert!(
            unit.contains(&format!(
                "RootDirectory=/run/cix/closed-roots/{unit_name}\n"
            )),
            "{unit}"
        );
        assert!(unit.contains("\nUser=cix-stack-web\n"), "{unit}");
        roots.push(nss(&unit));
    }
    assert_ne!(roots[0], roots[1]);
}

#[test]
fn a_consumer_starts_after_the_instances_of_a_producer_with_handover() {
    let (directory, mut checked, compose_path) = fixture();
    checked
        .services
        .get_mut("worker")
        .unwrap()
        .declaration
        .handover = Some(Box::new(crate::model::Handover {
        within: Some("30s".into()),
        retire: None,
    }));
    let generation = directory.path().join("generation");
    render_generation(
        &checked,
        &compose_path,
        &generation,
        &HostCapabilities::all_supported(),
    )
    .unwrap();
    let web = fs::read_to_string(generation.join("units/cix-stack-web.service")).unwrap();
    let after = web
        .lines()
        .find_map(|line| line.strip_prefix("After="))
        .unwrap()
        .split(' ')
        .collect::<Vec<_>>();
    assert!(after.contains(&"cix-stack-worker@blue.service"), "{web}");
    assert!(after.contains(&"cix-stack-worker@green.service"), "{web}");
    assert!(!after.contains(&"cix-stack-worker.service"), "{web}");
}

#[test]
fn the_target_of_a_composite_wants_both_instances() {
    let (directory, mut checked, compose_path) = fixture();
    checked
        .services
        .get_mut("web")
        .unwrap()
        .declaration
        .handover = Some(Box::new(crate::model::Handover {
        within: Some("30s".into()),
        retire: None,
    }));
    let generation = directory.path().join("generation");
    render_generation(
        &checked,
        &compose_path,
        &generation,
        &HostCapabilities::all_supported(),
    )
    .unwrap();
    let target = fs::read_to_string(generation.join("units/cix-stack.target")).unwrap();
    let wants = target
        .lines()
        .find_map(|line| line.strip_prefix("Wants="))
        .unwrap()
        .split(' ')
        .collect::<Vec<_>>();
    assert!(wants.contains(&"cix-stack-web@blue.service"), "{target}");
    assert!(wants.contains(&"cix-stack-web@green.service"), "{target}");
    assert!(!wants.contains(&"cix-stack-web.service"), "{target}");
}

#[test]
fn scheduled_apps_render_timer_snapshots_and_are_wanted_instead_of_services() {
    let (directory, mut checked, compose_path) = fixture();
    let worker = checked.services.get_mut("worker").unwrap();
    worker.kind = cix_manifest::ManifestKind::App;
    worker.declaration.schedule = Some("Mon *-*-* 12:00:00".into());
    let generation = directory.path().join("generation");
    render_generation(
        &checked,
        &compose_path,
        &generation,
        &HostCapabilities::all_supported(),
    )
    .unwrap();
    let timer = fs::read_to_string(generation.join("units/cix-stack-worker.timer")).unwrap();
    let expected = fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/cix-stack-worker.timer"),
    )
    .unwrap();
    assert_eq!(timer, expected);
    let target = fs::read_to_string(generation.join("units/cix-stack.target")).unwrap();
    assert!(target.contains("cix-stack-worker.timer"), "{target}");
    assert!(!target.contains("cix-stack-worker.service"), "{target}");

    checked
        .services
        .get_mut("worker")
        .unwrap()
        .declaration
        .persistent = Some(true);
    checked
        .services
        .get_mut("worker")
        .unwrap()
        .declaration
        .jitter = Some("5m".into());
    let configured = directory.path().join("configured");
    render_generation(
        &checked,
        &compose_path,
        &configured,
        &HostCapabilities::all_supported(),
    )
    .unwrap();
    let timer = fs::read_to_string(configured.join("units/cix-stack-worker.timer")).unwrap();
    let expected = fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/cix-stack-worker-persistent.timer"),
    )
    .unwrap();
    assert_eq!(timer, expected);
}

#[test]
fn compose_shm_override_wins_over_the_item() {
    let (directory, mut checked, compose_path) = fixture();
    checked.services.get_mut("web").unwrap().declaration.shm = Some(Shm {
        group: None,
        size: Some("96M".into()),
    });
    let generation = directory.path().join("generation");
    let manifest = render_generation(
        &checked,
        &compose_path,
        &generation,
        &HostCapabilities::all_supported(),
    )
    .unwrap();
    let unit = fs::read_to_string(generation.join("units/cix-stack-web.service")).unwrap();
    assert!(
        unit.contains("TemporaryFileSystem=/dev/shm:mode=1777,nosuid,nodev,size=100663296"),
        "{unit}"
    );
    assert_eq!(manifest.services["web"].shm.as_deref(), Some("96M"));
}

#[test]
fn compose_stop_timeout_projects_to_the_unit() {
    let (directory, mut checked, compose_path) = fixture();
    checked
        .services
        .get_mut("web")
        .unwrap()
        .declaration
        .stop_timeout = Some("45s".into());
    let generation = directory.path().join("generation");
    render_generation(
        &checked,
        &compose_path,
        &generation,
        &HostCapabilities::all_supported(),
    )
    .unwrap();
    let unit = fs::read_to_string(generation.join("units/cix-stack-web.service")).unwrap();
    assert!(unit.contains("TimeoutStopSec=45s"), "{unit}");
}

#[test]
fn compose_limits_and_restart_project_to_the_unit_and_apps_never_restart() {
    let (directory, mut checked, compose_path) = fixture();
    let web = checked.services.get_mut("web").unwrap();
    web.declaration.limits = Some(Box::new(crate::model::Limits {
        memory: Some("512M".into()),
        memory_high: Some("400M".into()),
        cpu: Some("50%".into()),
        cpus: Some("0,2-3".into()),
        nice: Some(5),
        files: Some(2048),
    }));
    web.declaration.restart = Some(Restart::On(crate::model::RestartTuning {
        delay: Some("2s".into()),
        burst: Some(3),
        window: Some("2min".into()),
    }));
    checked
        .services
        .get_mut("worker")
        .unwrap()
        .declaration
        .restart = Some(Restart::Off);
    let generation = directory.path().join("generation");
    render_generation(
        &checked,
        &compose_path,
        &generation,
        &HostCapabilities::all_supported(),
    )
    .unwrap();
    let web = fs::read_to_string(generation.join("units/cix-stack-web.service")).unwrap();
    for line in [
        "MemoryMax=536870912\n",
        "MemoryHigh=419430400\n",
        "CPUQuota=50%\n",
        "AllowedCPUs=0,2-3\n",
        "Nice=5\n",
        "LimitNOFILE=2048\n",
        "Restart=on-failure\nRestartSec=2s\n",
        "StartLimitIntervalSec=2min\nStartLimitBurst=3\n",
    ] {
        assert!(web.contains(line), "{line}: {web}");
    }
    assert!(
        !web.contains("RestartSteps"),
        "a burst keeps the delay fixed: {web}"
    );
    let worker = fs::read_to_string(generation.join("units/cix-stack-worker.service")).unwrap();
    assert!(!worker.contains("Restart"), "{worker}");

    let app = checked.services.get_mut("worker").unwrap();
    app.declaration.restart = None;
    app.kind = cix_manifest::ManifestKind::App;
    let generation = directory.path().join("generation-app");
    render_generation(
        &checked,
        &compose_path,
        &generation,
        &HostCapabilities::all_supported(),
    )
    .unwrap();
    let app = fs::read_to_string(generation.join("units/cix-stack-worker.service")).unwrap();
    assert!(!app.contains("Restart"), "{app}");
}

#[test]
fn an_shm_group_gets_one_holder_and_its_members_join_both_kinds() {
    let (directory, mut checked, compose_path) = fixture();
    for (name, size) in [("web", Some("64M")), ("worker", None)] {
        let service = checked.services.get_mut(name).unwrap();
        service.shm_group = Some("bus".into());
        service.declaration.shm = Some(Shm {
            group: Some("bus".into()),
            size: size.map(str::to_owned),
        });
    }
    let generation = directory.path().join("generation");
    let manifest = render_generation(
        &checked,
        &compose_path,
        &generation,
        &HostCapabilities::all_supported(),
    )
    .unwrap();
    assert_eq!(
        manifest.units["cix-stack-shm-bus.service"].kind,
        UnitKind::Edge
    );
    let holder = fs::read_to_string(generation.join("units/cix-stack-shm-bus.service")).unwrap();
    assert_golden(&holder, "cix-stack-shm-bus.service");
    let group = shm_group_name("stack", "bus");
    let sysusers = fs::read_to_string(generation.join("sysusers.d/cix-stack.conf")).unwrap();
    assert!(sysusers.contains(&format!("g {group} - -")), "{sysusers}");
    for name in ["web", "worker"] {
        let unit =
            fs::read_to_string(generation.join(format!("units/cix-stack-{name}.service"))).unwrap();
        for line in [
            "BindPaths=/run/cix-compose/stack/shm/bus:/dev/shm\n",
            "IPCNamespacePath=/run/cix-compose/stack/ipc/bus\n",
            "UMask=0002\n",
        ] {
            assert!(unit.contains(line), "{line}: {unit}");
        }
        assert!(!unit.contains("PrivateIPC"), "{unit}");
        assert!(
            unit.lines()
                .any(|line| line.starts_with("Requires=")
                    && line.contains("cix-stack-shm-bus.service")),
            "{unit}"
        );
        assert!(
            unit.lines()
                .any(|line| line.starts_with("SupplementaryGroups=")
                    && line.split_whitespace().any(|value| value.ends_with(&group))),
            "{unit}"
        );
    }
}

#[test]
fn host_egress_reads_the_uplink_resolver_and_asks_for_loopback_without_one() {
    let (directory, mut checked, compose_path) = fixture();
    checked.services.get_mut("web").unwrap().egress = true;
    let resolv = directory.path().join("uplink-resolv.conf");
    let render = |checked: &CheckResult, name: &str| {
        render_generation_with_leases(
            checked,
            &compose_path,
            &directory.path().join(name),
            &HostCapabilities::all_supported(),
            &BTreeMap::new(),
            &resolv,
        )
    };
    fs::write(&resolv, "nameserver 192.0.2.53\n").unwrap();
    render(&checked, "uplink").unwrap();
    let web =
        fs::read_to_string(directory.path().join("uplink/units/cix-stack-web.service")).unwrap();
    assert!(
        web.contains(&format!(
            "BindReadOnlyPaths={}:/etc/resolv.conf\nBindReadOnlyPaths=-/etc/hosts\n",
            resolv.display()
        )),
        "{web}"
    );
    assert!(
        web.contains("IPAddressDeny=localhost\nIPAddressDeny=10.231.0.0/16\n"),
        "{web}"
    );
    assert!(!web.contains("IPAddressAllow"), "{web}");
    assert!(!web.contains("PrivateNetwork"), "{web}");

    fs::write(&resolv, "nameserver 127.0.0.53\n").unwrap();
    let error = format!("{:#}", render(&checked, "stub").unwrap_err());
    assert!(error.contains("children.web"), "{error}");
    assert!(
        error.contains(
            "declare CLAIM loopback in the item or give the service \"loopback\": true in compose"
        ),
        "{error}"
    );

    checked.services.get_mut("web").unwrap().loopback = true;
    render(&checked, "granted").unwrap();
    let web =
        fs::read_to_string(directory.path().join("granted/units/cix-stack-web.service")).unwrap();
    assert!(!web.contains("IPAddressDeny=localhost"), "{web}");
    assert!(web.contains("IPAddressDeny=10.231.0.0/16\n"), "{web}");
}

#[test]
fn host_shared_and_reclassified_directories_render_their_distinct_mechanisms() {
    let (directory, mut checked, compose_path) = fixture();
    checked
        .services
        .get_mut("web")
        .unwrap()
        .declaration
        .identity = Some("hostuser".into());
    checked.services.get_mut("web").unwrap().directories = vec![
        DirectoryClaim {
            path: "/run/app".into(),
            declared_role: Some(DirectoryRole::Run),
            role: Some(DirectoryRole::Run),
            writable: true,
            backing: DirectoryBacking::Host {
                path: "/tank/web".into(),
                idmap: true,
            },
        },
        DirectoryClaim {
            path: "/var/lib/web-shared".into(),
            declared_role: Some(DirectoryRole::State),
            role: Some(DirectoryRole::State),
            writable: true,
            backing: DirectoryBacking::Shared {
                name: "uploads".into(),
            },
        },
    ];
    checked.services.get_mut("worker").unwrap().directories = vec![
        DirectoryClaim {
            path: "/run/app".into(),
            declared_role: Some(DirectoryRole::Run),
            role: Some(DirectoryRole::Run),
            writable: true,
            backing: DirectoryBacking::Private,
        },
        DirectoryClaim {
            path: "/var/lib/app".into(),
            declared_role: Some(DirectoryRole::State),
            role: Some(DirectoryRole::Cache),
            writable: true,
            backing: DirectoryBacking::Private,
        },
        DirectoryClaim {
            path: "/var/lib/worker-shared".into(),
            declared_role: Some(DirectoryRole::State),
            role: Some(DirectoryRole::State),
            writable: true,
            backing: DirectoryBacking::Shared {
                name: "uploads".into(),
            },
        },
    ];
    let generation = directory.path().join("generation");
    let manifest = render_generation(
        &checked,
        &compose_path,
        &generation,
        &HostCapabilities::all_supported(),
    )
    .unwrap();
    let web = fs::read_to_string(generation.join("units/cix-stack-web.service")).unwrap();
    assert!(web.contains("User=hostuser"), "{web}");
    assert!(web.contains("DynamicUser=no"), "{web}");
    assert!(web.contains("BindPaths=/tank/web:/run/app:idmap"), "{web}");
    assert!(web.contains("RequiresMountsFor=/tank/web"), "{web}");
    assert!(web.contains("UMask=0002"), "{web}");
    let shared_group = shared_group("stack", "uploads");
    assert!(
        web.lines().any(|line| {
            line.strip_prefix("SupplementaryGroups=")
                .is_some_and(|groups| groups.split_whitespace().any(|group| group == shared_group))
        }),
        "{web}"
    );
    let worker = fs::read_to_string(generation.join("units/cix-stack-worker.service")).unwrap();
    assert!(
        worker.lines().any(|line| {
            line.strip_prefix("SupplementaryGroups=")
                .is_some_and(|groups| groups.split_whitespace().any(|group| group == shared_group))
        }),
        "{worker}"
    );
    assert!(
        worker.contains("CacheDirectory=cix-stack-worker cix-stack-worker/var/lib/app"),
        "{worker}"
    );
    assert!(
        !worker.contains("StateDirectory=cix-stack-worker cix-stack-worker/var/lib/app"),
        "{worker}"
    );
    let shared =
        fs::read_to_string(generation.join("units/cix-stack-shared-uploads.service")).unwrap();
    assert!(
        shared.contains("StateDirectory=cix-compose/stack/shared/uploads"),
        "{shared}"
    );
    assert!(shared.contains("StateDirectoryMode=2770"), "{shared}");
    assert!(!shared.contains(r"\n"), "{shared}");
    assert!(manifest.services["web"]
        .directories
        .iter()
        .any(|directory| directory.backing == DirectoryBackingKind::Host));
    assert!(manifest.services["worker"]
        .directories
        .iter()
        .any(|directory| directory.backing == DirectoryBackingKind::Shared));
}

#[test]
fn rendering_is_byte_deterministic() {
    let (directory, checked, compose_path) = fixture();
    let left = directory.path().join("left");
    let right = directory.path().join("right");
    render_generation(
        &checked,
        &compose_path,
        &left,
        &HostCapabilities::all_supported(),
    )
    .unwrap();
    render_generation(
        &checked,
        &compose_path,
        &right,
        &HostCapabilities::all_supported(),
    )
    .unwrap();
    for relative in [
        "compose.json",
        "cix.lock",
        "manifest.json",
        "sysusers.d/cix-stack.conf",
        "units/cix-stack-web.service",
        "units/cix-stack-worker.service",
        "units/cix-stack-edge-shared.service",
        "units/cix-stack-web-http.socket",
        "units/cix-stack-worker-http.socket",
        "units/cix-stack.slice",
        "units/cix-stack.target",
    ] {
        assert_eq!(
            fs::read(left.join(relative)).unwrap(),
            fs::read(right.join(relative)).unwrap(),
            "{relative}"
        );
    }
}

#[test]
fn identical_inputs_have_the_same_generation_store_path() {
    let (_directory, checked, compose_path) = fixture();
    let capabilities = HostCapabilities::all_supported();
    let left = build_generation(&checked, &compose_path, &capabilities).unwrap();
    let right = build_generation(&checked, &compose_path, &capabilities).unwrap();
    assert_eq!(left.store_path, right.store_path);
}

#[test]
fn unsupported_host_records_one_minimal_degradation() {
    let (directory, checked, compose_path) = fixture();
    let generation = directory.path().join("generation");
    let capabilities = HostCapabilities::private_pids_with_persistent_directories_unsupported(
        "synthetic realization failure",
    );
    let manifest = render_generation(&checked, &compose_path, &generation, &capabilities).unwrap();

    assert_eq!(
        manifest.degradations,
        vec![ManifestDegradation {
            unit: "cix-stack-worker.service".into(),
            property: "PrivatePIDs=yes".into(),
            reason: "synthetic realization failure".into(),
        }]
    );
    let worker = fs::read_to_string(generation.join("units/cix-stack-worker.service")).unwrap();
    let web = fs::read_to_string(generation.join("units/cix-stack-web.service")).unwrap();
    assert!(!worker.contains("PrivatePIDs="));
    assert!(web.contains("PrivatePIDs=yes"));
}

#[test]
fn capable_host_records_no_degradation() {
    let (directory, checked, compose_path) = fixture();
    let generation = directory.path().join("generation");
    let manifest = render_generation(
        &checked,
        &compose_path,
        &generation,
        &HostCapabilities::all_supported(),
    )
    .unwrap();

    assert!(manifest.degradations.is_empty());
    let worker = fs::read_to_string(generation.join("units/cix-stack-worker.service")).unwrap();
    assert!(worker.contains("PrivatePIDs=yes"));
}

#[test]
fn compose_services_stamp_selectors_and_opt_into_a_log_namespace() {
    let (directory, mut checked, compose_path) = fixture();
    checked.compose.log_namespace = true;
    let generation = directory.path().join("generation");
    render_generation(
        &checked,
        &compose_path,
        &generation,
        &HostCapabilities::all_supported(),
    )
    .unwrap();
    let web = fs::read_to_string(generation.join("units/cix-stack-web.service")).unwrap();
    assert!(web.contains("LogExtraFields=CIX_COMPOSITE=stack CIX_SERVICE=web CIX_ITEM=/nix/store/00000000000000000000000000000000-web"), "{web}");
    assert!(web.contains("LogNamespace=cix-stack"), "{web}");
}

#[test]
fn the_loopback_of_a_pod_is_not_reported_as_that_of_the_host() {
    let (_directory, mut checked, _) = fixture();
    let web = checked.services.get_mut("web").unwrap();
    web.egress = true;
    web.loopback = true;
    assert_eq!(opened(web), ["egress", "loopback"]);
    web.pod = Some(String::new());
    assert_eq!(opened(web), ["egress"]);
}

#[test]
fn pod_units_attach_members_render_egress_and_choose_publish_tiers() {
    let (directory, mut checked, compose_path) = fixture();
    checked.pods.insert(
        String::new(),
        crate::network::CheckedPod {
            path: String::new(),
            egress: true,
        },
    );
    for service in checked.services.values_mut() {
        service.pod = Some(String::new());
        service.config.listeners.clear();
    }
    checked.services.get_mut("worker").unwrap().egress = true;
    checked.publishes = vec![
        crate::network::CheckedPublish {
            name: "fd".into(),
            service: "web".into(),
            surface: "http".into(),
            address: "127.0.0.1:18080".parse().unwrap(),
            pod: String::new(),
            kind: PublishKind::Listener,
        },
        crate::network::CheckedPublish {
            name: "tcp".into(),
            service: "worker".into(),
            surface: "http".into(),
            address: "127.0.0.1:18081".parse().unwrap(),
            pod: String::new(),
            kind: PublishKind::Port { target: 8080 },
        },
    ];
    let generation = directory.path().join("generation-pod");
    let manifest = render_generation(
        &checked,
        &compose_path,
        &generation,
        &HostCapabilities::all_supported(),
    )
    .unwrap();

    let netns = fs::read_to_string(generation.join("units/cix-stack-netns.service")).unwrap();
    assert!(netns.contains("ip netns add cix-stack-netns"), "{netns}");
    assert!(
        netns.contains("route replace default via 10.231.0.1"),
        "{netns}"
    );
    let web = fs::read_to_string(generation.join("units/cix-stack-web.service")).unwrap();
    assert!(
        web.contains("NetworkNamespacePath=/run/netns/cix-stack-netns"),
        "{web}"
    );
    assert!(web.contains("IPAddressDeny=any"), "{web}");
    let worker = fs::read_to_string(generation.join("units/cix-stack-worker.service")).unwrap();
    assert!(
        worker.contains("NetworkNamespacePath=/run/netns/cix-stack-netns"),
        "{worker}"
    );
    assert!(!worker.contains("IPAddressDeny=any"), "{worker}");
    assert!(
        worker.contains("BindReadOnlyPaths=/etc/resolv.conf:/etc/resolv.conf"),
        "{worker}"
    );
    let fd = fs::read_to_string(generation.join("units/cix-stack-publish-fd.socket")).unwrap();
    assert!(fd.contains("Service=cix-stack-web.service"), "{fd}");
    let proxy =
        fs::read_to_string(generation.join("units/cix-stack-publish-tcp-proxy.service")).unwrap();
    let fixture = |name: &str| {
        fs::read_to_string(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures")
                .join(name),
        )
        .unwrap()
    };
    assert_eq!(netns, fixture("cix-stack-netns.service"));
    assert_golden(&web, "cix-stack-web-pod.service");
    assert_eq!(proxy, fixture("cix-stack-publish-tcp-proxy.service"));
    assert_eq!(
        fs::read_to_string(generation.join("network/80-cix-stack-cix0.network")).unwrap(),
        fixture("80-cix-stack-cix0.network")
    );
    assert_eq!(
        fs::read_to_string(generation.join("network/80-cxaed6a92dh.network")).unwrap(),
        fixture("80-cxaed6a92dh.network")
    );
    assert!(
        proxy.contains("systemd-socket-proxyd 127.0.0.1:8080"),
        "{proxy}"
    );
    assert!(
        proxy.contains("JoinsNamespaceOf=cix-stack-netns.service"),
        "{proxy}"
    );
    assert!(manifest.network_files.contains("80-cix-stack-cix0.network"));
}
