//! Commands that systemd runs as root, outside the sandbox, next to a service (`+`).

use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};

/// The `Exec*=` value that runs `command`, a quoted command line with an absolute program,
/// with `+` and without the environment of the unit. That environment holds the ENV of the
/// item, and a variable such as `LD_PRELOAD` would run code of the item as root.
pub fn host_command(command: &str) -> Result<String> {
    let binary = std::env::current_exe().context("finding cix for a host command")?;
    line(&launcher(&binary), command, cfg!(debug_assertions))
}

/// Whether a host command of a system unit runs on the mounts of the host: always, except in
/// a debug build without a launcher.
pub(crate) fn on_host_mounts() -> Result<bool> {
    let binary = std::env::current_exe().context("finding cix for a host command")?;
    Ok(!cfg!(debug_assertions) || launcher(&binary).is_file())
}

fn launcher(binary: &Path) -> PathBuf {
    let prefix = binary.parent().and_then(Path::parent);
    prefix
        .unwrap_or(Path::new("/"))
        .join("libexec/cix/clean-exec")
}

/// A debug build has no launcher next to it, and only then may a command go without.
fn line(launcher: &Path, command: &str, debug_build: bool) -> Result<String> {
    if launcher.is_file() {
        return Ok(format!("+{} {command}", launcher.display()));
    }
    if debug_build {
        return Ok(format!("+{command}"));
    }
    bail!(
        "{} is missing, so cix cannot run a command as root apart from the environment of the service; install the packaged cix",
        launcher.display()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_other_code_writes_a_plus_command() {
        let crates = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
        let mut directories = ["cix-run/src", "cix-compose/src"]
            .map(|directory| crates.join(directory))
            .to_vec();
        while let Some(directory) = directories.pop() {
            for entry in std::fs::read_dir(directory).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    directories.push(path);
                    continue;
                }
                if path.extension().is_none_or(|extension| extension != "rs")
                    || path.ends_with("host_command.rs")
                    || path.ends_with("tests.rs")
                {
                    continue;
                }
                let text = std::fs::read_to_string(&path).unwrap();
                let code = text.split("#[cfg(test)]").next().unwrap();
                for plus in ["\"+{", "\"-+", "=+", "\"+/"] {
                    assert!(!code.contains(plus), "{}: {plus}", path.display());
                }
            }
        }
    }

    #[test]
    fn a_host_command_goes_through_the_launcher_or_is_refused() {
        let prefix = tempfile::tempdir().unwrap();
        let path = launcher(&prefix.path().join("bin/.cix-wrapped"));
        assert_eq!(path, prefix.path().join("libexec/cix/clean-exec"));
        assert!(line(&path, "/bin/rm -f /x", false).is_err());
        assert_eq!(
            line(&path, "/bin/rm -f /x", true).unwrap(),
            "+/bin/rm -f /x"
        );
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "").unwrap();
        assert_eq!(
            line(&path, "/bin/rm -f /x", false).unwrap(),
            format!("+{} /bin/rm -f /x", path.display())
        );
    }
}
