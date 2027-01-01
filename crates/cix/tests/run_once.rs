//! cix starts a program exactly once: it probes the sandbox first and never starts a program
//! again because its unit failed. Each test counts the program's runs on its output. The probe
//! changes nothing but what cix drops from the sandbox, so the later tests compare a run with a
//! control run on the same host.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::{Mutex, MutexGuard};

use anyhow::{Context, Result};
use cix_test_support::{add_to_store, command_succeeds, find_program, nixpkgs_program};

// These tests share the user manager's cix-run.slice: while one unit there is stopping, systemd
// refuses to start another ("transaction is destructive"), so they run one at a time.
static SLICE: Mutex<()> = Mutex::new(());

fn one_at_a_time() -> MutexGuard<'static, ()> {
    SLICE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn user_manager() -> bool {
    let available = command_succeeds("systemctl", &["--user", "show-environment"])
        && command_succeeds("nix", &["--version"]);
    if !available {
        eprintln!("skipping: requires Nix and a running systemd user manager");
    }
    available
}

fn item(directory: &Path, manifest: serde_json::Value) -> Result<PathBuf> {
    fs::create_dir_all(directory)?;
    fs::write(
        directory.join("cix-manifest.json"),
        serde_json::to_vec_pretty(&manifest)?,
    )?;
    add_to_store(directory)
}

fn cix(args: &[&str], env: &[(&str, &str)]) -> Result<Output> {
    Command::new("timeout")
        .arg("120")
        .arg(env!("CARGO_BIN_EXE_cix"))
        .args(args)
        .envs(env.iter().copied())
        .output()
        .context("failed to invoke cix")
}

fn runs(output: &Output, mark: &str) -> usize {
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter(|line| *line == mark)
        .count()
}

/// The cases in which the earlier retry after a failed unit ran an app twice or three times.
#[test]
fn an_app_runs_once_whatever_it_prints_or_exits_with() -> Result<()> {
    let _slice = one_at_a_time();
    if !user_manager() {
        return Ok(());
    }
    let shell = nixpkgs_program("bash", "sh")?;
    let temporary = tempfile::tempdir()?;
    type Case = (&'static str, &'static [(&'static str, &'static str)], i32);
    let cases: &[Case] = &[
        ("printf oops >&2; exit 3", &[], 3),
        ("exit 226", &[], 226),
        ("exit 218", &[], 218),
        (
            "echo namespace >&2; exit 3",
            &[("SYSTEMD_LOG_LEVEL", "warning")],
            3,
        ),
        (
            "echo namespace >&2; exit 3",
            &[("SYSTEMD_LOG_TIME", "1")],
            3,
        ),
        ("true", &[], 0),
    ];
    for (index, (script, env, code)) in cases.iter().enumerate() {
        let app = item(
            &temporary.path().join(format!("app-{index}")),
            serde_json::json!({
                "cixManifest": 0,
                "kind": "app",
                "start": [shell, "-c", format!("echo ran; {script}")]
            }),
        )?;
        let output = cix(&["run", path_str(&app)?, "--user"], env)?;
        assert_eq!(runs(&output, "ran"), 1, "{script} {env:?}: {output:?}");
        assert_eq!(
            output.status.code(),
            Some(*code),
            "{script} {env:?}: {output:?}"
        );
    }
    Ok(())
}

/// Some user managers run an app's program and then fail the unit in a control process after
/// it. cix reports the failure and does not run the program again.
#[test]
fn an_app_whose_unit_fails_after_its_program_ran_runs_once() -> Result<()> {
    let _slice = one_at_a_time();
    if !user_manager() {
        return Ok(());
    }
    let shell = nixpkgs_program("bash", "sh")?;
    let temporary = tempfile::tempdir()?;
    let app = item(
        &temporary.path().join("app"),
        serde_json::json!({"cixManifest": 0, "kind": "app", "start": [shell, "-c", "echo ran"]}),
    )?;
    // Stands in for systemd-run on such a host: the app's unit runs its program on the host,
    // then fails. Probe units go to the real systemd-run.
    let bin = temporary.path().join("bin");
    fs::create_dir(&bin)?;
    let fake = bin.join("systemd-run");
    fs::write(
        &fake,
        format!(
            "#!{host_shell}\ncase \" $* \" in\n  *\" --unit=cix-run-\"*) ;;\n  *) exec {real} \"$@\" ;;\nesac\nwhile [ \"$1\" != \"--\" ]; do shift; done\nshift\n\"$@\"\necho \"Failed to set up mount namespacing: Operation not supported\" >&2\nexit 1\n",
            host_shell = find_program("sh")?,
            real = find_program("systemd-run")?,
        ),
    )?;
    fs::set_permissions(&fake, fs::Permissions::from_mode(0o755))?;
    let path = path_with(&bin)?;
    let output = cix(&["run", path_str(&app)?, "--user"], &[("PATH", &path)])?;
    assert_eq!(runs(&output, "ran"), 1, "{output:?}");
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    Ok(())
}

/// A readiness probe is a control process, which some user managers fail next to parts of the
/// sandbox they accept for the main process. The service starts once, keeps every part of the
/// sandbox this host can do, and is not restarted.
#[test]
fn a_service_with_a_readiness_probe_starts_once_with_its_sandbox() -> Result<()> {
    let _slice = one_at_a_time();
    if !user_manager() {
        return Ok(());
    }
    let python = nixpkgs_program("python3", "python3")?;
    let temporary = tempfile::tempdir()?;
    // The probe runs cix inside the sandbox, where the workspace under HOME is hidden.
    let helper = add_to_store(Path::new(env!("CARGO_BIN_EXE_cix")))?;
    let port = 20000 + std::process::id() % 20000;
    let service = item(
        &temporary.path().join("service"),
        serde_json::json!({
            "cixManifest": 0,
            "start": [python, "-m", "http.server", port.to_string(), "--bind", "127.0.0.1"],
            "ports": {"http": {"value": port, "protocol": "tcp"}},
            // The program is PID 1 of its namespace, which ignores SIGTERM; python handles SIGINT.
            "stopSignal": "SIGINT",
            "readiness": {"type": "tcp", "target": format!("tcp://127.0.0.1:{port}"), "timeout": "30s"}
        }),
    )?;
    let output = cix(
        &["run", path_str(&service)?, "--user", "--detach"],
        &[("CIX_RUNTIME_HELPER", path_str(&helper)?)],
    )?;
    assert!(output.status.success(), "{output:?}");
    let unit = String::from_utf8(output.stdout.clone())?.trim().to_owned();
    let show = Command::new("systemctl")
        .args(["--user", "show", &unit, "--property"])
        .arg("NRestarts,PrivateUsers,ProtectSystem,ProtectHome,PrivateTmp,ActiveState")
        .output()?;
    let units = Command::new("systemctl")
        .args(["--user", "list-units", "--all", "--plain", "--no-legend"])
        .arg(format!("cix-run-{}-*", service_name(&unit)))
        .output()?;
    let _ = Command::new("systemctl")
        .args(["--user", "stop", &unit])
        .output();
    let show = String::from_utf8(show.stdout)?;
    for expected in [
        "NRestarts=0",
        "PrivateUsers=yes",
        "ProtectSystem=strict",
        "ProtectHome=yes",
        "PrivateTmp=yes",
        "ActiveState=active",
    ] {
        assert!(
            show.lines().any(|line| line == expected),
            "{expected}: {show} {output:?}"
        );
    }
    let units = String::from_utf8(units.stdout)?;
    assert_eq!(
        units.lines().count(),
        1,
        "one unit, no second start: {units}"
    );
    Ok(())
}

/// A debug command that fails is not restarted: it runs once and its status is cix's.
#[test]
fn a_failing_debug_command_runs_once() -> Result<()> {
    let _slice = one_at_a_time();
    if !user_manager() {
        return Ok(());
    }
    let shell = nixpkgs_program("bash", "sh")?;
    let temporary = tempfile::tempdir()?;
    let service = item(
        &temporary.path().join("service"),
        serde_json::json!({"cixManifest": 0, "start": [shell, "-c", "sleep 300"]}),
    )?;
    let output = cix(
        &[
            "debug",
            path_str(&service)?,
            "--user",
            "--",
            &shell,
            "-c",
            "echo MARK; exit 3",
        ],
        &[],
    )?;
    assert_eq!(runs(&output, "MARK"), 1, "{output:?}");
    assert_eq!(output.status.code(), Some(3), "{output:?}");
    Ok(())
}

/// A service with a managed directory keeps the sandbox of the same service without one: no
/// `+` cleanup next to its bind costs the sandbox.
#[test]
fn a_service_with_a_state_directory_keeps_the_sandbox_of_one_without() -> Result<()> {
    let _slice = one_at_a_time();
    let Some(target) = usable() else {
        return Ok(());
    };
    let temporary = tempfile::tempdir()?;
    let mut sandboxes = Vec::new();
    for (name, dirs) in [
        ("plain", serde_json::json!({})),
        ("stateful", serde_json::json!({"state": [target]})),
    ] {
        let service = item(
            &temporary
                .path()
                .join(format!("{name}-{}", std::process::id())),
            serde_json::json!({"cixManifest": 0, "start": looping("")?, "dirs": dirs}),
        )?;
        let unit = start(&service, &[])?;
        sandboxes.push(show(&unit, SANDBOX)?);
        stop(&unit);
    }
    assert_eq!(sandboxes[0], sandboxes[1]);
    Ok(())
}

/// A probe that systemd-run could not start tells cix nothing: cix stops without running the
/// program, and the next run keeps what this host can do.
#[test]
fn a_probe_that_could_not_run_weakens_no_later_run() -> Result<()> {
    let _slice = one_at_a_time();
    if !user_manager() {
        return Ok(());
    }
    let shell = nixpkgs_program("bash", "sh")?;
    let temporary = tempfile::tempdir()?;
    let app = item(
        &temporary.path().join("app"),
        serde_json::json!({"cixManifest": 0, "kind": "app", "start": [shell, "-c", "echo ran"]}),
    )?;
    let bin = temporary.path().join("bin");
    fs::create_dir(&bin)?;
    let fake = bin.join("systemd-run");
    fs::write(
        &fake,
        format!(
            "#!{host_shell}\ncase \" $* \" in\n  *\" --unit=cix-probe-\"*) if [ ! -e {lost} ]; then : > {lost}; echo \"Failed to start transient service unit: Connection timed out\" >&2; exit 1; fi ;;\nesac\nexec {real} \"$@\"\n",
            host_shell = find_program("sh")?,
            lost = temporary.path().join("lost").display(),
            real = find_program("systemd-run")?,
        ),
    )?;
    fs::set_permissions(&fake, fs::Permissions::from_mode(0o755))?;
    forget_probes();
    let lost = cix(
        &["run", path_str(&app)?, "--user"],
        &[("PATH", &path_with(&bin)?)],
    )?;
    assert_eq!(runs(&lost, "ran"), 0, "{lost:?}");
    assert!(!lost.status.success(), "{lost:?}");
    let next = cix(&["run", path_str(&app)?, "--user"], &[])?;
    forget_probes();
    let control = cix(&["run", path_str(&app)?, "--user"], &[])?;
    assert_eq!(runs(&next, "ran"), 1, "{next:?}");
    assert_eq!(warnings(&next), warnings(&control), "{next:?} {control:?}");
    Ok(())
}

/// A run whose environment names other directories than the user manager's finds the bind
/// source missing: cix stops with the reason, and later runs keep their sandbox.
#[test]
fn a_missing_bind_source_fails_the_run_and_weakens_no_later_one() -> Result<()> {
    let _slice = one_at_a_time();
    let Some(target) = usable() else {
        return Ok(());
    };
    let shell = nixpkgs_program("bash", "sh")?;
    let temporary = tempfile::tempdir()?;
    let app = item(
        &temporary
            .path()
            .join(format!("state-{}", std::process::id())),
        serde_json::json!({
            "cixManifest": 0,
            "kind": "app",
            "start": [shell, "-c", "echo ran"],
            "dirs": {"state": [target]}
        }),
    )?;
    let control = cix(&["run", path_str(&app)?, "--user"], &[])?;
    let elsewhere = temporary.path().join("elsewhere");
    let missing = cix(
        &["run", path_str(&app)?, "--user"],
        &[("XDG_STATE_HOME", path_str(&elsewhere)?)],
    )?;
    let after = cix(&["run", path_str(&app)?, "--user"], &[])?;
    assert_eq!(runs(&missing, "ran"), 0, "{missing:?}");
    assert!(
        String::from_utf8_lossy(&missing.stderr).contains("the program did not start"),
        "{missing:?}"
    );
    assert_eq!(runs(&after, "ran"), 1, "{after:?}");
    assert_eq!(
        warnings(&after),
        warnings(&control),
        "{after:?} {control:?}"
    );
    Ok(())
}

/// The probe's `true` comes from the store, so a `true` in a directory the sandbox hides
/// changes nothing.
#[test]
fn a_true_that_the_sandbox_hides_changes_nothing() -> Result<()> {
    let _slice = one_at_a_time();
    if !user_manager() {
        return Ok(());
    }
    let shell = nixpkgs_program("bash", "sh")?;
    let temporary = tempfile::tempdir()?;
    let app = item(
        &temporary.path().join("app"),
        serde_json::json!({"cixManifest": 0, "kind": "app", "start": [shell, "-c", "echo /home/*"]}),
    )?;
    let home = std::env::var("HOME").context("HOME is not set")?;
    let hidden = tempfile::tempdir_in(home)?;
    fs::copy(
        fs::canonicalize(nixpkgs_program("coreutils", "true")?)?,
        hidden.path().join("true"),
    )?;
    let control = cix(&["run", path_str(&app)?, "--user"], &[])?;
    let shadowed = cix(
        &["run", path_str(&app)?, "--user"],
        &[("PATH", &path_with(hidden.path())?)],
    )?;
    assert!(control.status.success(), "{control:?}");
    assert_eq!(shadowed.stdout, control.stdout, "{shadowed:?}");
    assert_eq!(warnings(&shadowed), warnings(&control), "{shadowed:?}");
    Ok(())
}

/// The probe creates no managed directory, so starting a second instance leaves the runtime
/// directory the first one uses.
#[test]
fn a_second_instance_leaves_the_runtime_directory_of_the_first() -> Result<()> {
    let _slice = one_at_a_time();
    let Some(target) = usable() else {
        return Ok(());
    };
    let temporary = tempfile::tempdir()?;
    let name = format!("rundir-{}", std::process::id());
    let service = item(
        &temporary.path().join(&name),
        serde_json::json!({
            "cixManifest": 0,
            "start": looping(&format!("echo first > {target}/mark; "))?,
            "env": {"PORT": {"default": "20001"}},
            "ports": {"http": {"env": "PORT", "protocol": "tcp"}},
            "dirs": {"run": [target]}
        }),
    )?;
    let runtime = std::env::var("XDG_RUNTIME_DIR").context("XDG_RUNTIME_DIR is not set")?;
    let mark = Path::new(&runtime)
        .join(format!("cix-run-{name}"))
        .join(target.trim_start_matches('/'))
        .join("mark");
    let first = start(&service, &["-p", "http=20001"])?;
    let written = (0..50).any(|_| {
        std::thread::sleep(std::time::Duration::from_millis(100));
        mark.exists()
    });
    let second = start(&service, &["-p", "http=20002"]);
    let kept = mark.exists();
    if let Ok(second) = &second {
        stop(second);
    }
    stop(&first);
    assert!(written, "the first instance wrote {}", mark.display());
    second?;
    assert!(kept, "{} survived the second start", mark.display());
    Ok(())
}

/// A scheduled app goes through the same probe as a run, so it reports the same degradations.
#[test]
fn a_scheduled_app_reports_what_a_run_reports() -> Result<()> {
    let _slice = one_at_a_time();
    if !user_manager() {
        return Ok(());
    }
    let shell = nixpkgs_program("bash", "sh")?;
    let temporary = tempfile::tempdir()?;
    let app = item(
        &temporary.path().join("app"),
        serde_json::json!({"cixManifest": 0, "kind": "app", "start": [shell, "-c", "echo ran"]}),
    )?;
    let run = cix(&["run", path_str(&app)?, "--user"], &[])?;
    let scheduled = cix(
        &[
            "run",
            path_str(&app)?,
            "--user",
            "--schedule",
            "*-*-* 00:00:00",
        ],
        &[],
    )?;
    let timer = String::from_utf8(scheduled.stdout.clone())?
        .trim()
        .to_owned();
    if let Some(stem) = timer.strip_suffix(".timer") {
        stop(&timer);
        let units = Path::new(&std::env::var("XDG_RUNTIME_DIR")?).join("systemd/user");
        for suffix in [".timer", ".service", "-root.service"] {
            let _ = fs::remove_file(units.join(format!("{stem}{suffix}")));
        }
        let _ = Command::new("systemctl")
            .args(["--user", "daemon-reload"])
            .output();
    }
    assert!(scheduled.status.success(), "{scheduled:?}");
    assert_eq!(
        warnings(&scheduled),
        warnings(&run),
        "{scheduled:?} {run:?}"
    );
    Ok(())
}

/// When systemd could not set up the program, its exit status is systemd's, and cix says so.
#[test]
fn an_app_that_systemd_could_not_start_says_so() -> Result<()> {
    let _slice = one_at_a_time();
    if !user_manager() {
        return Ok(());
    }
    let shell = nixpkgs_program("bash", "sh")?;
    let temporary = tempfile::tempdir()?;
    let name = format!("blocked-{}", std::process::id());
    let app = item(
        &temporary.path().join(&name),
        serde_json::json!({
            "cixManifest": 0,
            "kind": "app",
            "start": [shell, "-c", "echo ran"],
            "dirs": {"state": ["/var/lib/app"]}
        }),
    )?;
    let home = std::env::var("HOME").context("HOME is not set")?;
    let state = std::env::var("XDG_STATE_HOME").unwrap_or(format!("{home}/.local/state"));
    let blocker = Path::new(&state).join(format!("cix-run-{name}"));
    fs::create_dir_all(&state)?;
    fs::write(&blocker, "not a directory")?;
    let output = cix(&["run", path_str(&app)?, "--user"], &[]);
    fs::remove_file(&blocker)?;
    let output = output?;
    assert_eq!(runs(&output, "ran"), 0, "{output:?}");
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("the program did not start"),
        "{output:?}"
    );
    Ok(())
}

/// Under --user the unit has no `+` cleanup for its GC root; cix sweeps a link only once its
/// unit is gone, never one of a running service.
#[test]
fn the_gc_root_sweep_keeps_the_link_of_a_running_service() -> Result<()> {
    let _slice = one_at_a_time();
    if !user_manager() {
        return Ok(());
    }
    let shell = nixpkgs_program("bash", "sh")?;
    let temporary = tempfile::tempdir()?;
    let service = item(
        &temporary
            .path()
            .join(format!("rooted-{}", std::process::id())),
        serde_json::json!({"cixManifest": 0, "start": looping("")?}),
    )?;
    let app = item(
        &temporary.path().join("app"),
        serde_json::json!({"cixManifest": 0, "kind": "app", "start": [shell, "-c", "echo ran"]}),
    )?;
    let unit = start(&service, &[])?;
    let runtime = std::env::var("XDG_RUNTIME_DIR").context("XDG_RUNTIME_DIR is not set")?;
    let link = Path::new(&runtime).join(format!("cix/gcroots/{unit}.root"));
    let age = |link: &Path| {
        command_succeeds(
            "touch",
            &["-h", "-d", "2 hours ago", link.to_str().unwrap_or_default()],
        )
    };
    let aged = age(&link);
    let sweep = cix(&["run", path_str(&app)?, "--user"], &[])?;
    let kept = link.exists();
    let _ = Command::new("systemctl")
        .args(["--user", "stop", &unit])
        .output();
    let aged_again = age(&link);
    let sweep_again = cix(&["run", path_str(&app)?, "--user"], &[])?;
    let left = fs::symlink_metadata(&link).is_ok();
    assert!(aged && aged_again, "aged {}", link.display());
    assert!(sweep.status.success(), "{sweep:?}");
    assert!(kept, "the running service kept {}", link.display());
    assert!(sweep_again.status.success(), "{sweep_again:?}");
    assert!(!left, "the stopped service's {} was swept", link.display());
    Ok(())
}

const SANDBOX: &str = "PrivateUsers,ProtectSystem,ProtectHome,PrivateTmp";

/// The user manager, and a directory that exists on this host for a managed directory's bind.
fn usable() -> Option<&'static str> {
    if !user_manager() {
        return None;
    }
    let target = ["/srv", "/opt", "/mnt"]
        .into_iter()
        .find(|path| Path::new(path).is_dir());
    if target.is_none() {
        eprintln!("skipping: requires /srv, /opt or /mnt as a bind target");
    }
    target
}

/// A service's start command: `prefix`, then a loop that ends on SIGTERM or SIGINT.
fn looping(prefix: &str) -> Result<serde_json::Value> {
    let shell = nixpkgs_program("bash", "sh")?;
    let sleep = nixpkgs_program("coreutils", "sleep")?;
    Ok(serde_json::json!([
        shell,
        "-c",
        format!("{prefix}trap 'exit 0' TERM INT; while :; do {sleep} 1; done")
    ]))
}

fn start(service: &Path, args: &[&str]) -> Result<String> {
    let mut command = vec!["run", path_str(service)?, "--user", "--detach"];
    command.extend_from_slice(args);
    let output = cix(&command, &[])?;
    anyhow::ensure!(output.status.success(), "{output:?}");
    Ok(String::from_utf8(output.stdout)?.trim().to_owned())
}

fn show(unit: &str, properties: &str) -> Result<String> {
    let output = Command::new("systemctl")
        .args(["--user", "show", unit, "--property", properties])
        .output()?;
    Ok(String::from_utf8(output.stdout)?)
}

fn stop(unit: &str) {
    let _ = Command::new("systemctl")
        .args(["--user", "stop", unit])
        .output();
}

fn warnings(output: &Output) -> Vec<String> {
    String::from_utf8_lossy(&output.stderr)
        .lines()
        .filter(|line| line.starts_with("warning:"))
        .map(str::to_owned)
        .collect()
}

/// The cached probe decisions, so that the next run probes.
fn forget_probes() {
    if let Some(runtime) = std::env::var_os("XDG_RUNTIME_DIR") {
        let _ = fs::remove_dir_all(Path::new(&runtime).join("cix/probes"));
    }
}

fn path_with(directory: &Path) -> Result<String> {
    let path = std::env::join_paths(std::iter::once(directory.to_path_buf()).chain(
        std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()),
    ))?;
    Ok(path.to_str().context("PATH is not UTF-8")?.to_owned())
}

/// `cix-run-<service>-<nonce>.service` → `<service>`.
fn service_name(unit: &str) -> &str {
    let stem = unit
        .strip_prefix("cix-run-")
        .and_then(|rest| rest.strip_suffix(".service"))
        .unwrap_or(unit);
    stem.rsplit_once('-').map_or(stem, |(name, _)| name)
}

fn path_str(path: &Path) -> Result<&str> {
    path.to_str().context("store path was not UTF-8")
}
