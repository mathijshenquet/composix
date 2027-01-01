//! cix starts a program exactly once: it probes the sandbox first and never starts a program
//! again because its unit failed. Each test counts the program's runs on its output.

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
    let path = std::env::join_paths(std::iter::once(bin).chain(std::env::split_paths(
        &std::env::var_os("PATH").unwrap_or_default(),
    )))?;
    let path = path.to_str().context("PATH is not UTF-8")?;
    let output = cix(&["run", path_str(&app)?, "--user"], &[("PATH", path)])?;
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
