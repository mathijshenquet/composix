//! Host tests: the real functions of handover, as root in a throwaway namespace or VM, against
//! the fake `systemctl`, `sync`, `nix-env` and `nix-store` of `nix/host-tests`. They write to
//! `/run`, `/var/lib/cix-compose` and `/nix/store`, so a plain `cargo test` skips them;
//! `scripts/host-tests.sh` and the check `scenario-host-tests` run them, one at a time.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::Duration;

use crate::activation::{self, Layout, Mode};
use crate::host::{self, Lock};
use crate::instances::{self, Place};

const COMPOSITE: &str = "w";
const SERVICE: &str = "alerts";
const BLUE: &str = "cix-w-alerts@blue.service";
const GREEN: &str = "cix-w-alerts@green.service";
const FAKE: &str = "/run/cix-compose/fake";

/// A generation `n` of composite `w` with `units`: (name, kind, service, text).
fn generation(n: u32, units: &[(&str, &str, &str, &str)]) -> PathBuf {
    let path = PathBuf::from(format!("/nix/store/{n:032}-cix-compose-w-generation"));
    let _ = fs::remove_dir_all(&path);
    fs::create_dir_all(path.join("units")).unwrap();
    let mut entries = serde_json::Map::new();
    for (unit, kind, service, text) in units {
        let text = match unit.split_once('@') {
            Some((_, instance)) if *kind == "instance" => {
                let instance = instance.strip_suffix(".service").unwrap();
                let file = crate::instances::env_file(COMPOSITE, service, instance);
                format!("{text}\nEnvironmentFile={}\n", file.display())
            }
            _ => (*text).to_owned(),
        };
        fs::write(path.join("units").join(unit), text).unwrap();
        let mut entry = serde_json::json!({ "kind": kind });
        if !service.is_empty() {
            entry["service"] = (*service).into();
        }
        entries.insert((*unit).into(), entry);
    }
    let services = units
        .iter()
        .filter(|(_, kind, _, _)| *kind == "instance")
        .map(|(_, _, service, _)| {
            let declaration = serde_json::json!({
                "itemService": service, "storePath": "/x", "narHash": "x",
                "handover": { "within": "3s" }
            });
            ((*service).to_owned(), declaration)
        })
        .collect::<serde_json::Map<_, _>>();
    let manifest = serde_json::json!({ "name": COMPOSITE, "units": entries, "services": services });
    fs::write(path.join("manifest.json"), manifest.to_string()).unwrap();
    path
}

/// Generations 1, 2 and 3 in which only the instances of `alerts` differ.
fn three() -> (PathBuf, PathBuf, PathBuf) {
    let version = |n: u32, text: &str| {
        generation(
            n,
            &[
                (BLUE, "instance", SERVICE, text),
                (GREEN, "instance", SERVICE, text),
            ],
        )
    };
    (version(1, "one"), version(2, "two"), version(3, "three"))
}

fn reset() {
    for directory in [
        "/run/cix-compose",
        "/var/lib/cix-compose",
        "/run/systemd/system",
    ] {
        fs::create_dir_all(directory).unwrap();
        for entry in fs::read_dir(directory).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() && !path.is_symlink() {
                fs::remove_dir_all(path).unwrap();
            } else {
                fs::remove_file(path).unwrap();
            }
        }
    }
    let _ = fs::remove_file("/run/cix-compose.lock");
    fs::create_dir_all(FAKE).unwrap();
}

/// What the fake systemctl says about `unit`.
fn unit_state(unit: &str, properties: &str) {
    fs::write(format!("{FAKE}/{unit}"), properties).unwrap();
}

fn active_state(unit: &str) -> String {
    fs::read_to_string(format!("{FAKE}/{unit}"))
        .unwrap_or_default()
        .lines()
        .find_map(|line| line.strip_prefix("ActiveState="))
        .unwrap_or("inactive")
        .to_owned()
}

/// `colours` of `service` run, as the condition hook and systemd would have it; `ready` of
/// each.
fn running_of(service: &str, colours: &[(&str, bool)]) {
    let mut runs = serde_json::Map::new();
    for (colour, ready) in colours {
        let unit = instances::unit_name(&format!("cix-w-{service}.service"), colour);
        unit_state(
            &unit,
            &format!("ActiveState=active\nSubState=running\nInvocationID=i-{colour}\n"),
        );
        runs.insert(
            (*colour).into(),
            serde_json::json!({ "invocation": format!("i-{colour}"), "ready": ready }),
        );
    }
    fs::create_dir_all("/run/cix-compose/w/instances").unwrap();
    fs::write(runs_file(service), serde_json::to_vec(&runs).unwrap()).unwrap();
}

fn running(colours: &[(&str, bool)]) {
    running_of(SERVICE, colours);
}

fn runs_file(service: &str) -> String {
    format!("/run/cix-compose/w/instances/{service}.runs")
}

fn place(target: &str, candidate: Option<&str>, generations: &[(&str, &Path)]) -> Place {
    Place {
        target: target.into(),
        candidate: candidate.map(Into::into),
        generation: generations
            .iter()
            .map(|(colour, path)| ((*colour).to_owned(), path.to_path_buf()))
            .collect(),
    }
}

fn record() -> Place {
    instances::read_record(COMPOSITE, SERVICE).unwrap().unwrap()
}

/// `generation` is active, after `history`.
fn active(generation: &Path, history: &[&Path]) {
    fs::create_dir_all("/var/lib/cix-compose/w").unwrap();
    let link = Path::new("/var/lib/cix-compose/w/active");
    let _ = fs::remove_file(link);
    std::os::unix::fs::symlink(generation, link).unwrap();
    let history = history
        .iter()
        .map(|path| format!("{}\n", path.display()))
        .collect::<String>();
    fs::write("/var/lib/cix-compose/w/generations", history).unwrap();
}

/// `units` of `generation` are linked.
fn linked(generation: &Path, units: &[&str]) {
    for unit in units {
        let link = Path::new("/run/systemd/system").join(unit);
        let _ = fs::remove_file(&link);
        std::os::unix::fs::symlink(generation.join("units").join(unit), link).unwrap();
    }
}

/// The open change: `generations` linked, and `pending` waiting for its handovers.
fn journal(generations: &[&Path], pending: Option<(&Path, &[&Path])>) {
    let mut journal = serde_json::json!({ "generations": generations, "stopped": [] });
    if let Some((generation, history)) = pending {
        journal["pending"] = serde_json::json!({ "generation": generation, "history": history });
    }
    fs::write("/run/cix-compose/w.json", journal.to_string()).unwrap();
}

fn calls(program: &str) -> usize {
    fs::read_to_string("/run/cix-compose/calls")
        .unwrap_or_default()
        .lines()
        .filter(|line| line.split(' ').next() == Some(program))
        .count()
}

fn host_lock() -> Lock {
    Lock::host().unwrap()
}

/// What `instance` of `service` does when it starts and says READY, as the hooks would.
fn say_ready_of(service: &str, instance: &str) {
    let mut runs: BTreeMap<String, serde_json::Value> =
        serde_json::from_slice(&fs::read(runs_file(service)).unwrap()).unwrap();
    runs.insert(
        instance.into(),
        serde_json::json!({ "invocation": format!("i-{instance}"), "ready": false }),
    );
    fs::write(runs_file(service), serde_json::to_vec(&runs).unwrap()).unwrap();
    unit_state(
        &instances::unit_name(&format!("cix-w-{service}.service"), instance),
        &format!("ActiveState=active\nSubState=running\nInvocationID=i-{instance}\n"),
    );
    instances::ready(COMPOSITE, service, instance).unwrap();
}

fn say_ready(instance: &str) {
    say_ready_of(SERVICE, instance);
}

/// Waits until a request for the flock on `path` waits in the kernel: the thread that
/// made it has done all it does before that lock. A fixed sleep is too short on a slow
/// machine, and the race the test is about then does not happen.
fn until_blocked_on(path: &Path) {
    use std::os::unix::fs::MetadataExt;
    let inode = format!(":{}", fs::metadata(path).unwrap().ino());
    let started = std::time::Instant::now();
    while !fs::read_to_string("/proc/locks")
        .unwrap()
        .lines()
        .any(|line| {
            line.contains("->") && line.split_whitespace().any(|word| word.ends_with(&inode))
        })
    {
        assert!(
            started.elapsed() < Duration::from_secs(120),
            "nothing waits for {}",
            path.display()
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
#[ignore = "a host test: scripts/host-tests.sh"]
fn ready_completes_the_pending_change() {
    reset();
    let (one, two, _) = three();
    active(&one, &[&one]);
    linked(&one, &[BLUE]);
    linked(&two, &[GREEN]);
    running(&[("blue", true)]);
    instances::write_record(COMPOSITE, SERVICE, &place("blue", None, &[("blue", &one)])).unwrap();
    journal(&[&one, &two], Some((&two, &[&one, &two])));
    instances::begin(COMPOSITE, &two, &BTreeSet::from([SERVICE.to_owned()])).unwrap();
    let (done, finished) = mpsc::channel();
    std::thread::spawn(move || {
        say_ready("green");
        done.send(()).unwrap();
    });
    finished.recv_timeout(Duration::from_secs(60)).unwrap();
    assert_eq!(record().target, "green");
    assert_eq!(active_state(GREEN), "active");
    assert!(calls("sync") >= 1);
    drop(host_lock());
    assert_eq!(host::active_generation(COMPOSITE).unwrap(), Some(two));
}

#[test]
#[ignore = "a host test: scripts/host-tests.sh"]
fn a_stale_run_of_a_colour_does_not_refuse_its_next_start() {
    reset();
    let (one, two, three) = three();
    running(&[("green", true)]);
    let mut runs: BTreeMap<String, serde_json::Value> =
        serde_json::from_slice(&fs::read(runs_file(SERVICE)).unwrap()).unwrap();
    runs.insert(
        "blue".into(),
        serde_json::json!({ "invocation": "ended-without-a-hook", "ready": true }),
    );
    fs::write(runs_file(SERVICE), serde_json::to_vec(&runs).unwrap()).unwrap();
    instances::write_record(
        COMPOSITE,
        SERVICE,
        &place("green", None, &[("blue", &one), ("green", &two)]),
    )
    .unwrap();
    journal(&[&two, &three], Some((&three, &[&two, &three])));
    instances::begin(COMPOSITE, &three, &BTreeSet::from([SERVICE.to_owned()])).unwrap();
    assert!(matches!(
        instances::condition(COMPOSITE, SERVICE, "blue").unwrap(),
        instances::Condition::Start
    ));
    assert_eq!(record().candidate.as_deref(), Some("blue"));
}

#[test]
#[ignore = "a host test: scripts/host-tests.sh"]
fn a_commit_that_fails_at_ready_is_tried_once_by_the_hook() {
    reset();
    let (one, two, _) = three();
    active(&one, &[&one]);
    linked(&one, &[BLUE]);
    linked(&two, &[GREEN]);
    running(&[("blue", true), ("green", false)]);
    instances::write_record(
        COMPOSITE,
        SERVICE,
        &place("blue", Some("green"), &[("blue", &one), ("green", &two)]),
    )
    .unwrap();
    journal(&[&one, &two], Some((&two, &[&one, &two])));
    fs::write("/run/cix-compose/fail-sync", "").unwrap();
    let (done, finished) = mpsc::channel();
    std::thread::spawn(move || {
        instances::ready(COMPOSITE, SERVICE, "green").unwrap();
        done.send(()).unwrap();
    });
    finished
        .recv_timeout(Duration::from_secs(60))
        .expect("the READY hook returns while the commit fails");
    assert!(calls("sync") <= 2, "{} commits", calls("sync"));
    assert_eq!(record().target, "green");
    fs::remove_file("/run/cix-compose/fail-sync").unwrap();
    activation::complete(&Layout::system(), COMPOSITE).unwrap();
    assert_eq!(host::active_generation(COMPOSITE).unwrap(), Some(two));
}

#[test]
#[ignore = "a host test: scripts/host-tests.sh"]
fn an_up_whose_commit_fails_stays_at_active() {
    reset();
    let version = |n: u32, text: &str| {
        generation(
            n,
            &[
                (BLUE, "instance", SERVICE, "same"),
                (GREEN, "instance", SERVICE, "same"),
                ("cix-w-x.service", "service", "x", text),
            ],
        )
    };
    let (one, two) = (version(1, "one"), version(2, "two"));
    active(&one, &[&one]);
    linked(&one, &[BLUE, "cix-w-x.service"]);
    running(&[("blue", true)]);
    unit_state("cix-w-x.service", "ActiveState=active\n");
    instances::write_record(COMPOSITE, SERVICE, &place("blue", None, &[("blue", &one)])).unwrap();
    {
        let _composite = Lock::composite(COMPOSITE).unwrap();
        let host = host_lock();
        fs::write("/run/cix-compose/fail-sync", "").unwrap();
        activation::transition(
            &Layout::system(),
            &host,
            COMPOSITE,
            &two,
            &BTreeSet::new(),
            Mode::Transaction,
            &[one.clone(), two.clone()],
            || Ok(()),
        )
        .unwrap_err();
        fs::remove_file("/run/cix-compose/fail-sync").unwrap();
    }
    assert_eq!(
        host::active_generation(COMPOSITE).unwrap(),
        Some(one.clone())
    );
    assert_eq!(record().generation["blue"], one);
    assert_eq!(
        fs::read_link("/run/systemd/system/cix-w-x.service").unwrap(),
        one.join("units/cix-w-x.service")
    );
}

#[test]
#[ignore = "a host test: scripts/host-tests.sh"]
fn an_up_whose_commit_fails_after_active_moved_commits_nothing_older() {
    reset();
    let version = |n: u32, text: &str| {
        generation(
            n,
            &[
                (BLUE, "instance", SERVICE, "same"),
                (GREEN, "instance", SERVICE, "same"),
                ("cix-w-x.service", "service", "x", text),
            ],
        )
    };
    let (one, two) = (version(1, "one"), version(2, "two"));
    active(&one, &[&one]);
    linked(&one, &[BLUE, "cix-w-x.service"]);
    running(&[("blue", true)]);
    unit_state("cix-w-x.service", "ActiveState=active\n");
    instances::write_record(COMPOSITE, SERVICE, &place("blue", None, &[("blue", &one)])).unwrap();
    {
        let _composite = Lock::composite(COMPOSITE).unwrap();
        let host = host_lock();
        // The disk is full at the second sync of the commit, after active moved to two.
        fs::write("/run/cix-compose/fail-sync", "1").unwrap();
        let _ = activation::transition(
            &Layout::system(),
            &host,
            COMPOSITE,
            &two,
            &BTreeSet::new(),
            Mode::Transaction,
            &[one.clone(), two.clone()],
            || Ok(()),
        );
    }
    // The release of the lock completes from the records: they must not take it back to one.
    let active = host::active_generation(COMPOSITE).unwrap().unwrap();
    let linked = fs::read_link("/run/systemd/system/cix-w-x.service").unwrap();
    assert_eq!(linked, active.join("units/cix-w-x.service"));
    assert_eq!(record().generation["blue"], active);
}

#[test]
#[ignore = "a host test: scripts/host-tests.sh"]
fn an_up_whose_services_took_over_waits_for_the_commit_at_most_within() {
    reset();
    let pair = |n: u32, a: &str| {
        let mut entries = Vec::new();
        for colour in ["blue", "green"] {
            entries.push((format!("cix-w-a@{colour}.service"), "a", a.to_owned()));
            entries.push((format!("cix-w-b@{colour}.service"), "b", "same".to_owned()));
        }
        let entries = entries
            .iter()
            .map(|(name, service, text)| (name.as_str(), "instance", *service, text.as_str()))
            .collect::<Vec<_>>();
        generation(n, &entries)
    };
    let (one, two) = (pair(1, "one"), pair(2, "two"));
    active(&one, &[&one]);
    journal(&[&one, &two], Some((&two, &[&one, &two])));
    running_of("a", &[("blue", true), ("green", false)]);
    // b did not change; its target runs but has not said READY again, as after a crash.
    running_of("b", &[("blue", false)]);
    let candidate = place("blue", Some("green"), &[("blue", &one), ("green", &two)]);
    instances::write_record(COMPOSITE, "a", &candidate).unwrap();
    instances::write_record(COMPOSITE, "b", &place("blue", None, &[("blue", &two)])).unwrap();
    let manifest = activation::load_manifest(&two).unwrap();
    let goal = two.clone();
    let (done, finished) = mpsc::channel();
    std::thread::spawn(move || {
        let result = crate::runtime::watch_handovers(
            COMPOSITE,
            &goal,
            &manifest,
            &BTreeSet::from(["a".to_owned()]),
        );
        done.send(result).unwrap();
    });
    say_ready_of("a", "green");
    let said = finished
        .recv_timeout(Duration::from_secs(60))
        .expect("the up ends once within has passed after the last took over")
        .unwrap_err();
    assert!(
        format!("{said:#}").contains(
            "a took over, and the commit of w waits for blue of b to say READY; the change stays open"
        ),
        "{said:#}"
    );
    assert_eq!(host::active_generation(COMPOSITE).unwrap(), Some(one));
    say_ready_of("b", "blue");
    assert_eq!(host::active_generation(COMPOSITE).unwrap(), Some(two));
}

#[test]
#[ignore = "a host test: scripts/host-tests.sh"]
fn a_rollback_that_meets_ready_goes_back_one_version() {
    reset();
    let (one, two, three) = three();
    active(&two, &[&one, &two]);
    linked(&two, &[BLUE]);
    linked(&three, &[GREEN]);
    running(&[("blue", true), ("green", false)]);
    instances::write_record(
        COMPOSITE,
        SERVICE,
        &place("blue", Some("green"), &[("blue", &two), ("green", &three)]),
    )
    .unwrap();
    journal(&[&two, &three], Some((&three, &[&one, &two, &three])));
    // The rollback finds the record under this lock, and READY comes meanwhile.
    let service = instances::lock(COMPOSITE, SERVICE).unwrap();
    let rollback = std::thread::spawn(|| crate::runtime::rollback(COMPOSITE, false));
    until_blocked_on(&instances::directory(COMPOSITE).join(format!("{SERVICE}.lock")));
    let mut flipped = record();
    flipped.target = "green".into();
    flipped.candidate = None;
    instances::write_record(COMPOSITE, SERVICE, &flipped).unwrap();
    running(&[("blue", true), ("green", true)]);
    drop(service);
    // READY of blue as soon as the rollback made it the candidate, however long that takes.
    while !rollback.is_finished() {
        if record().candidate.as_deref() == Some("blue") {
            say_ready("blue");
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let result = rollback.join().unwrap();
    assert_eq!(record().generation["blue"], two, "{result:?}");
    result.unwrap();
    assert_eq!(host::active_generation(COMPOSITE).unwrap(), Some(two));
}

#[test]
#[ignore = "a host test: scripts/host-tests.sh"]
fn an_older_up_does_not_stop_the_candidate_of_a_newer_one() {
    reset();
    let (one, two, three) = three();
    active(&one, &[&one]);
    linked(&one, &[BLUE]);
    running(&[("blue", true)]);
    // A rollback has just withdrawn the candidate of the up to two.
    instances::write_record(
        COMPOSITE,
        SERVICE,
        &place("blue", None, &[("blue", &one), ("green", &two)]),
    )
    .unwrap();
    let newer = Lock::composite(COMPOSITE).unwrap();
    let manifest = activation::load_manifest(&two).unwrap();
    let goal = two.clone();
    let older = std::thread::spawn(move || {
        crate::runtime::watch_handovers(
            COMPOSITE,
            &goal,
            &manifest,
            &BTreeSet::from([SERVICE.to_owned()]),
        )
    });
    until_blocked_on(&Path::new("/run/cix-compose").join(format!("{COMPOSITE}.lock")));
    // The up to three took the lock first, and its candidate runs.
    journal(&[&one, &three], Some((&three, &[&one, &three])));
    instances::begin(COMPOSITE, &three, &BTreeSet::from([SERVICE.to_owned()])).unwrap();
    running(&[("blue", true), ("green", false)]);
    drop(newer);
    let said = older.join().unwrap().unwrap_err();
    assert_eq!(record().candidate.as_deref(), Some("green"), "{said:#}");
    assert_eq!(record().generation["green"], three);
    assert_eq!(active_state(GREEN), "active");
}

#[test]
#[ignore = "a host test: scripts/host-tests.sh"]
fn a_refused_change_stops_nothing_and_leaves_active_working() {
    reset();
    let instance = "[Unit]\nRequires=cix-w-shared-x.service\n";
    let one = generation(
        1,
        &[
            (BLUE, "instance", SERVICE, instance),
            (GREEN, "instance", SERVICE, instance),
            ("cix-w-shared-x.service", "edge", "", "one"),
            ("cix-w-old.service", "service", "old", "old"),
        ],
    );
    let two = generation(
        2,
        &[
            (BLUE, "instance", SERVICE, instance),
            (GREEN, "instance", SERVICE, instance),
            ("cix-w-shared-x.service", "edge", "", "two"),
        ],
    );
    active(&one, &[&one]);
    linked(&one, &[BLUE, "cix-w-shared-x.service", "cix-w-old.service"]);
    running(&[("blue", true)]);
    unit_state("cix-w-shared-x.service", "ActiveState=active\n");
    unit_state("cix-w-old.service", "ActiveState=active\n");
    instances::write_record(COMPOSITE, SERVICE, &place("blue", None, &[("blue", &one)])).unwrap();
    let host = host_lock();
    let transition = |goal: &Path| {
        activation::transition(
            &Layout::system(),
            &host,
            COMPOSITE,
            goal,
            &BTreeSet::new(),
            Mode::Transaction,
            &[goal.to_path_buf()],
            || Ok(()),
        )
    };
    let refused = transition(&two).unwrap_err();
    assert!(
        format!("{refused:#}").contains("cix refuses such a change"),
        "{refused:#}"
    );
    assert_eq!(active_state("cix-w-old.service"), "active");
    assert!(!Path::new("/run/cix-compose/w.json").exists());
    for _ in 0..2 {
        transition(&one).unwrap();
        assert_eq!(active_state("cix-w-old.service"), "active");
    }
}

#[test]
#[ignore = "a host test: scripts/host-tests.sh"]
fn a_first_up_that_never_says_ready_ends_after_within() {
    reset();
    let (one, _, _) = three();
    unit_state(BLUE, "Job=7\n");
    let (done, finished) = mpsc::channel();
    std::thread::spawn(move || {
        let host = host_lock();
        let result = activation::transition(
            &Layout::system(),
            &host,
            COMPOSITE,
            &one,
            &BTreeSet::new(),
            Mode::Transaction,
            std::slice::from_ref(&one),
            || Ok(()),
        );
        done.send(result.map(|_| ())).unwrap();
    });
    let error = finished
        .recv_timeout(Duration::from_secs(60))
        .expect("the up returns after within")
        .unwrap_err();
    assert!(
        format!("{error:#}").contains(&format!("{BLUE} did not say READY within 3s")),
        "{error:#}"
    );
    // Nothing ran before it, so the failed first up stops it, as without handover.
    assert_eq!(active_state(BLUE), "inactive");
    assert!(!Path::new("/run/systemd/system").join(BLUE).exists());
}

#[test]
#[ignore = "a host test: scripts/host-tests.sh"]
fn a_service_that_fails_leaves_the_handover_of_another_alone() {
    reset();
    let pair = |n: u32, text: &str| {
        let units = ["a", "b"].map(|service| {
            (
                ["blue", "green"].map(|colour| format!("cix-w-{service}@{colour}.service")),
                service,
            )
        });
        let entries = units
            .iter()
            .flat_map(|(names, service)| names.iter().map(move |name| (name, *service)))
            .map(|(name, service)| (name.as_str(), "instance", service, text))
            .collect::<Vec<_>>();
        generation(n, &entries)
    };
    let (one, two) = (pair(1, "one"), pair(2, "two"));
    active(&one, &[&one]);
    journal(&[&one, &two], Some((&two, &[&one, &two])));
    running_of("a", &[("blue", true), ("green", false)]);
    running_of("b", &[("blue", true)]);
    let candidate = place("blue", Some("green"), &[("blue", &one), ("green", &two)]);
    instances::write_record(COMPOSITE, "a", &candidate).unwrap();
    // The candidate of b exited before READY, and its stop hook withdrew it.
    let exited = place("blue", None, &[("blue", &one), ("green", &two)]);
    instances::write_record(COMPOSITE, "b", &exited).unwrap();
    let manifest = activation::load_manifest(&two).unwrap();
    let goal = two.clone();
    let up = std::thread::spawn(move || {
        crate::runtime::watch_handovers(
            COMPOSITE,
            &goal,
            &manifest,
            &BTreeSet::from(["a".to_owned(), "b".to_owned()]),
        )
    });
    std::thread::sleep(Duration::from_secs(1));
    let a = instances::read_record(COMPOSITE, "a").unwrap().unwrap();
    assert_eq!(a.candidate.as_deref(), Some("green"));
    assert_eq!(active_state("cix-w-a@green.service"), "active");
    say_ready_of("a", "green");
    let said = format!("{:#}", up.join().unwrap().unwrap_err());
    assert!(
        said.contains("the new instance of b exited before it said READY"),
        "{said}"
    );
    let a = instances::read_record(COMPOSITE, "a").unwrap().unwrap();
    assert_eq!((a.target.as_str(), &a.generation["green"]), ("green", &two));
    assert_eq!(host::active_generation(COMPOSITE).unwrap(), Some(one));
}

#[test]
#[ignore = "a host test: scripts/host-tests.sh"]
fn a_candidate_starts_only_while_a_change_waits_for_it() {
    reset();
    let (one, two, _) = three();
    running(&[("blue", true)]);
    instances::write_record(
        COMPOSITE,
        SERVICE,
        &place("blue", Some("green"), &[("blue", &one), ("green", &two)]),
    )
    .unwrap();
    // After a reboot, or a start of the composite's target, with no change open.
    assert!(matches!(
        instances::condition(COMPOSITE, SERVICE, "green").unwrap(),
        instances::Condition::NotWanted
    ));
    assert!(matches!(
        instances::condition(COMPOSITE, SERVICE, "blue").unwrap(),
        instances::Condition::Start
    ));
    // A change that outlives the cix up that gave up waiting for it still counts.
    journal(&[&one, &two], Some((&two, &[&one, &two])));
    assert!(matches!(
        instances::condition(COMPOSITE, SERVICE, "green").unwrap(),
        instances::Condition::Start
    ));
}

#[test]
#[ignore = "a host test: scripts/host-tests.sh"]
fn a_ready_that_its_hook_could_not_record_completes_the_up() {
    reset();
    let (one, two, _) = three();
    active(&one, &[&one]);
    linked(&one, &[BLUE]);
    linked(&two, &[GREEN]);
    journal(&[&one, &two], Some((&two, &[&one, &two])));
    // The hook marked the run ready, and then failed to write the record.
    running(&[("blue", true), ("green", true)]);
    instances::write_record(
        COMPOSITE,
        SERVICE,
        &place("blue", Some("green"), &[("blue", &one), ("green", &two)]),
    )
    .unwrap();
    crate::runtime::watch_handovers(
        COMPOSITE,
        &two,
        &activation::load_manifest(&two).unwrap(),
        &BTreeSet::from([SERVICE.to_owned()]),
    )
    .unwrap();
    assert_eq!(record().target, "green");
    assert_eq!(host::active_generation(COMPOSITE).unwrap(), Some(two));
}

#[test]
#[ignore = "a host test: scripts/host-tests.sh"]
fn an_unreadable_record_keeps_only_its_own_service_down_at_a_boot() {
    reset();
    let units = ["a", "b"]
        .map(|service| ["blue", "green"].map(|colour| format!("cix-w-{service}@{colour}.service")));
    let entries = units
        .iter()
        .zip(["a", "b"])
        .flat_map(|(names, service)| names.iter().map(move |name| (name.as_str(), service)))
        .map(|(name, service)| (name, "instance", service, "one"))
        .collect::<Vec<_>>();
    let one = generation(1, &entries);
    active(&one, &[&one]);
    for service in ["a", "b"] {
        instances::write_record(COMPOSITE, service, &place("blue", None, &[("blue", &one)]))
            .unwrap();
    }
    fs::write("/var/lib/cix-compose/w/instances/b.json", "garbage").unwrap();
    let error = crate::runtime::activate(&[COMPOSITE.to_owned()], false).unwrap_err();
    assert!(
        format!("{error:#}").contains("could not activate: w"),
        "{error:#}"
    );
    assert_eq!(active_state("cix-w-a@blue.service"), "active");
    assert_eq!(active_state("cix-w-b@blue.service"), "inactive");
}

#[test]
#[ignore = "a host test: scripts/host-tests.sh"]
fn an_up_whose_candidate_a_rollback_withdrew_says_so() {
    reset();
    let (one, two, _) = three();
    active(&one, &[&one]);
    linked(&one, &[BLUE]);
    linked(&two, &[GREEN]);
    journal(&[&one, &two], Some((&two, &[&one, &two])));
    running(&[("blue", true), ("green", false)]);
    instances::write_record(
        COMPOSITE,
        SERVICE,
        &place("blue", Some("green"), &[("blue", &one), ("green", &two)]),
    )
    .unwrap();
    let manifest = activation::load_manifest(&two).unwrap();
    let goal = two.clone();
    let up = std::thread::spawn(move || {
        crate::runtime::watch_handovers(
            COMPOSITE,
            &goal,
            &manifest,
            &BTreeSet::from([SERVICE.to_owned()]),
        )
    });
    std::thread::sleep(Duration::from_millis(600));
    {
        // What cix rollback does first, with its locks.
        let _composite = Lock::composite(COMPOSITE).unwrap();
        let host = host_lock();
        assert!(activation::abort(&Layout::system(), &host, COMPOSITE)
            .unwrap()
            .is_some());
    }
    let said = format!("{:#}", up.join().unwrap().unwrap_err());
    assert!(
        said.contains(
            "a later cix up or cix rollback of w stopped or replaced the new instance of alerts"
        ),
        "{said}"
    );
    assert_eq!(host::active_generation(COMPOSITE).unwrap(), Some(one));
}
