use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Output};

use anyhow::{bail, Context, Result};
use cix_test_support::{add_to_store, command_succeeds, find_program};

#[test]
fn app_propagates_exit_status() -> Result<()> {
    if !command_succeeds("systemctl", &["--user", "show-environment"])
        || !command_succeeds("nix", &["--version"])
    {
        eprintln!("skipping: requires Nix and a running systemd user manager");
        return Ok(());
    }

    let temporary = tempfile::tempdir()?;
    let app = temporary.path().join("app-fixture");
    fs::create_dir(&app)?;
    let Some(shell) = app_shell()? else {
        return Ok(());
    };
    write_manifest(
        &app,
        serde_json::json!({
            "cixManifest": 0,
            "kind": "app",
            "start": [shell, "-c", "echo d47-app-output; exit 23"]
        }),
    )?;
    let app_store_path = add_to_store(&app)?;

    let result = cix(&["run", path_str(&app_store_path)?, "--user"])?;
    assert_eq!(result.status.code(), Some(23), "{result:?}");
    assert!(
        String::from_utf8_lossy(&result.stdout).contains("d47-app-output"),
        "app output was not streamed: {result:?}"
    );

    Ok(())
}

/// Some user managers start an app's program and then fail the unit in a later control process,
/// such as the GC-root cleanup. The program ran, so cix must not run it a second time.
#[test]
fn an_app_whose_unit_fails_after_its_program_ran_runs_once() -> Result<()> {
    if !command_succeeds("systemctl", &["--user", "show-environment"])
        || !command_succeeds("nix", &["--version"])
    {
        eprintln!("skipping: requires Nix and a running systemd user manager");
        return Ok(());
    }

    let temporary = tempfile::tempdir()?;
    let app = temporary.path().join("app-fixture");
    fs::create_dir(&app)?;
    let Some(shell) = app_shell()? else {
        return Ok(());
    };
    let runs = temporary.path().join("runs");
    write_manifest(
        &app,
        serde_json::json!({
            "cixManifest": 0,
            "kind": "app",
            "start": [shell, "-c", format!("echo ran >> {}; echo app-output", runs.display())]
        }),
    )?;
    let app_store_path = add_to_store(&app)?;

    // Stands in for systemd-run on such a host: the app's unit runs its program on the host,
    // then reports the failed cleanup as systemd-run does. Other units go to the real one.
    let bin = temporary.path().join("bin");
    fs::create_dir(&bin)?;
    let fake = bin.join("systemd-run");
    fs::write(
        &fake,
        format!(
            r#"#!{host_shell}
case " $* " in
  *" --unit=cix-run-"*) ;;
  *) exec {real} "$@" ;;
esac
while [ "$1" != "--" ]; do shift; done
shift
"$@"
echo "Failed to set up mount namespacing: Operation not supported" >&2
echo "          Finished with result: exit-code" >&2
echo "Main processes terminated with: code=exited, status=0/SUCCESS" >&2
exit 1
"#,
            host_shell = find_program("sh")?,
            real = find_program("systemd-run")?,
        ),
    )?;
    fs::set_permissions(&fake, fs::Permissions::from_mode(0o755))?;
    let path = std::env::join_paths(std::iter::once(bin).chain(std::env::split_paths(
        &std::env::var_os("PATH").unwrap_or_default(),
    )))?;

    let result = Command::new(env!("CARGO_BIN_EXE_cix"))
        .args(["run", path_str(&app_store_path)?, "--user"])
        .env("PATH", path)
        .env("CIX_PRIVATE_DEVICES_PROBE", "supported")
        .output()
        .context("failed to invoke cix")?;
    assert_eq!(
        fs::read_to_string(&runs)
            .unwrap_or_default()
            .lines()
            .count(),
        1,
        "the app must run exactly once: {result:?}"
    );
    assert_eq!(result.status.code(), Some(0), "{result:?}");
    assert_eq!(String::from_utf8_lossy(&result.stdout), "app-output\n");
    assert!(
        String::from_utf8_lossy(&result.stderr).contains("cix does not run it again"),
        "the failed unit must be a visible warning: {result:?}"
    );
    Ok(())
}

/// A store-backed shell for an app fixture, or None (with a skip notice) when there is none.
fn app_shell() -> Result<Option<String>> {
    let shell = find_program("sh")?;
    if Path::new(&shell).starts_with("/nix/store") {
        return Ok(Some(shell));
    }
    match store_shell() {
        Ok(shell) => Ok(Some(shell)),
        Err(error) => {
            eprintln!("skipping: requires a store-backed shell for the app fixture: {error:#}");
            Ok(None)
        }
    }
}

fn cix(args: &[&str]) -> Result<Output> {
    Command::new(env!("CARGO_BIN_EXE_cix"))
        .args(args)
        .output()
        .context("failed to invoke cix")
}

fn write_manifest(directory: &Path, value: serde_json::Value) -> Result<()> {
    fs::write(
        directory.join("cix-manifest.json"),
        serde_json::to_vec_pretty(&value)?,
    )?;
    Ok(())
}

fn store_shell() -> Result<String> {
    // Tests may use the ambient registry only to replace a host PATH shell with a store path.
    let output = Command::new("nix")
        .args(["build", "--print-out-paths", "--no-link", "nixpkgs#bash"])
        .output()
        .context("failed to obtain a store-backed shell")?;
    if !output.status.success() {
        bail!(
            "nix build nixpkgs#bash failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }

    let output = String::from_utf8(output.stdout)?;
    output
        .lines()
        .map(|store_path| Path::new(store_path).join("bin/sh"))
        .find(|shell| shell.starts_with("/nix/store") && shell.is_file())
        .map(|shell| shell.to_string_lossy().into_owned())
        .context("nix build nixpkgs#bash did not provide /nix/store/.../bin/sh")
}

fn path_str(path: &Path) -> Result<&str> {
    path.to_str().context("store path was not UTF-8")
}
