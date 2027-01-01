use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context, Result};
use cix_run::config::ResolvedConfig;
use cix_run::runtime::{start_service, stop_service};
use cix_run::spec::Spec;
use cix_test_support::{add_to_store, command_succeeds, nixpkgs_program, wait_for};

#[test]
fn user_run_persists_in_the_managed_state_directory() -> Result<()> {
    if !command_succeeds("systemctl", &["--user", "show-environment"])
        || !command_succeeds("nix", &["--version"])
    {
        eprintln!("skipping: requires Nix and a running systemd user manager");
        return Ok(());
    }

    let nonce = format!(
        "{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    );
    let temporary = std::env::temp_dir().join(format!("cix-run-integration-{nonce}"));
    let fixture = temporary.join("fixture");
    let app_state = PathBuf::from("/var/lib/cix-run-integration-test");
    let host_root = user_state_root()?.join("cix-run-integration-test");
    let host_timestamp = host_root.join("var/lib/cix-run-integration-test/timestamp");
    let host_state = host_timestamp.parent().unwrap().to_owned();
    fs::create_dir_all(fixture.join("bin"))?;

    let shell = nixpkgs_program("bash", "sh")?;
    let date = nixpkgs_program("coreutils", "date")?;
    let sleep = nixpkgs_program("coreutils", "sleep")?;
    let script = format!(
        "#!{shell}\nset -eu\n{date} --iso-8601=seconds > {}/timestamp || {date} --iso-8601=seconds > {}/timestamp\nexec {sleep} 300\n",
        app_state.display(),
        host_state.display(),
    );
    let executable = fixture.join("bin/service");
    fs::write(&executable, script)?;
    make_executable(&executable)?;

    let json = serde_json::json!({
        "cixManifest": 0,
        "start": ["bin/service"],
        // PID 1 of its namespace ignores SIGTERM, and the stop would wait 90 s.
        "stopSignal": "SIGKILL",
        "dirs": {"state": [app_state]}
    });
    fs::write(
        fixture.join("cix-manifest.json"),
        serde_json::to_vec_pretty(&json)?,
    )?;

    let store_path = add_to_store(&fixture)?;
    let spec = Spec::load(&store_path)?;
    let service = spec.select_service(None)?.1;
    let config = ResolvedConfig::resolve(service, &[], &[])?;
    if host_timestamp.exists() {
        fs::remove_file(&host_timestamp)?;
    }

    let started = start_service(&store_path, "integration-test", service, &config, true)?;
    let guard = UnitGuard {
        name: started.name.clone(),
    };
    wait_for(&host_timestamp, Duration::from_secs(10))?;
    let active = Command::new("systemctl")
        .args(["--user", "is-active", "--quiet", &started.name])
        .status()?;
    if !active.success() {
        bail!("{} did not remain active", started.name);
    }
    stop_service(&started.name, true)?;
    std::mem::forget(guard);
    fs::remove_file(&host_timestamp)?;
    fs::remove_dir_all(&host_root)?;
    fs::remove_dir_all(&temporary)?;
    Ok(())
}

struct UnitGuard {
    name: String,
}

impl Drop for UnitGuard {
    fn drop(&mut self) {
        let _ = stop_service(&self.name, true);
    }
}

fn user_state_root() -> Result<PathBuf> {
    if let Some(path) = std::env::var_os("XDG_STATE_HOME") {
        return Ok(path.into());
    }
    let home = std::env::var_os("HOME").context("HOME is not set")?;
    Ok(PathBuf::from(home).join(".local/state"))
}

#[cfg(unix)]
fn make_executable(path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let mut permissions = fs::metadata(path)?.permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(path, permissions)?;
    Ok(())
}
