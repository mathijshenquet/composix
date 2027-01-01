//! Host-side state of composites: the host-wide lock, the `active` generation,
//! Nix profiles and GC roots, and the commands cix runs against the host.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File},
    io::ErrorKind,
    path::{Path, PathBuf},
    process::{Command, Output},
};

use anyhow::{bail, Context, Result};

use crate::{generation::Manifest, unit_path};

const PROFILE_DIRECTORY: &str = "/nix/var/nix/profiles";
pub(crate) const STATE_DIRECTORY: &str = "/var/lib/cix-compose";
const GC_ROOT_DIRECTORY: &str = "/var/lib/cix-compose/gcroots";
const LOCK_PATH: &str = "/run/cix-compose.lock";

/// Held for the whole of `up`, `down`, `rollback`, `activate` and `prune`; the
/// kernel drops the lock when the process dies, so a killed run never wedges it.
pub(crate) struct HostLock {
    _file: File,
}

impl HostLock {
    pub(crate) fn acquire() -> Result<Self> {
        let file = File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(LOCK_PATH)
            .with_context(|| format!("opening host lock {LOCK_PATH}"))?;
        match file.try_lock() {
            Ok(()) => {}
            Err(fs::TryLockError::WouldBlock) => {
                eprintln!("waiting for another cix operation to finish (lock {LOCK_PATH})");
                file.lock()
                    .with_context(|| format!("waiting for host lock {LOCK_PATH}"))?;
            }
            Err(fs::TryLockError::Error(error)) => {
                return Err(error).with_context(|| format!("locking {LOCK_PATH}"))
            }
        }
        Ok(Self { _file: file })
    }
}

pub(crate) fn composite_directory(name: &str) -> PathBuf {
    Path::new(STATE_DIRECTORY).join(name)
}

fn active_path(name: &str) -> PathBuf {
    composite_directory(name).join("active")
}

/// The generation that should run, or `None` after `cix down`.
pub(crate) fn active_generation(name: &str) -> Result<Option<PathBuf>> {
    resolve_link(&active_path(name))
}

/// `active` is itself an indirect GC root; `nix-store --add-root` replaces the
/// link with a rename, so a reader never sees it missing.
pub(crate) fn set_active(name: &str, generation: &Path) -> Result<()> {
    let path = active_path(name);
    fs::create_dir_all(composite_directory(name))
        .with_context(|| format!("creating {}", composite_directory(name).display()))?;
    add_gc_root(&path, generation)
}

pub(crate) fn clear_active(name: &str) -> Result<()> {
    let path = active_path(name);
    match fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).with_context(|| format!("removing {}", path.display())),
    }
}

/// Every composite that names an active generation, sorted by name.
pub(crate) fn active_composites() -> Result<Vec<String>> {
    let mut names = Vec::new();
    let entries = match fs::read_dir(STATE_DIRECTORY) {
        Ok(entries) => entries,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(names),
        Err(error) => return Err(error).with_context(|| format!("listing {STATE_DIRECTORY}")),
    };
    for entry in entries {
        let entry = entry?;
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if validate_composite_name(&name).is_ok()
            && fs::symlink_metadata(entry.path().join("active")).is_ok()
        {
            names.push(name);
        }
    }
    names.sort();
    Ok(names)
}

fn resolve_link(path: &Path) -> Result<Option<PathBuf>> {
    match fs::canonicalize(path) {
        Ok(path) => Ok(Some(path)),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).with_context(|| format!("resolving {}", path.display())),
    }
}

pub(crate) fn profile_path(name: &str) -> PathBuf {
    Path::new(PROFILE_DIRECTORY).join(format!("cix-compose-{name}"))
}

fn profile_text(name: &str) -> String {
    profile_path(name).to_string_lossy().into_owned()
}

pub(crate) fn current_generation(name: &str) -> Result<Option<PathBuf>> {
    resolve_link(&profile_path(name))
}

/// The generation to compare with and to manage: what is active, else the
/// profile's current one (a composite that is down).
pub(crate) fn active_or_current_generation(name: &str) -> Result<Option<PathBuf>> {
    match active_generation(name)? {
        Some(generation) => Ok(Some(generation)),
        None => current_generation(name),
    }
}

pub(crate) struct ProfileGenerations {
    pub(crate) current: Option<u64>,
    pub(crate) paths: BTreeMap<u64, PathBuf>,
}

/// Reads the profile's `cix-compose-<name>-<N>-link` entries directly rather
/// than parsing `nix-env --list-generations`.
pub(crate) fn profile_generations(name: &str) -> Result<ProfileGenerations> {
    profile_generations_in(Path::new(PROFILE_DIRECTORY), name)
}

fn profile_generations_in(directory: &Path, name: &str) -> Result<ProfileGenerations> {
    let prefix = format!("cix-compose-{name}-");
    let mut paths = BTreeMap::new();
    let entries = match fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == ErrorKind::NotFound => {
            return Ok(ProfileGenerations {
                current: None,
                paths,
            })
        }
        Err(error) => {
            return Err(error).with_context(|| format!("listing {}", directory.display()))
        }
    };
    for entry in entries {
        let entry = entry?;
        let file_name = entry.file_name();
        let Some(number) = file_name
            .to_str()
            .and_then(|file| generation_number(file, &prefix))
        else {
            continue;
        };
        if let Some(path) = resolve_link(&entry.path())? {
            paths.insert(number, path);
        }
    }
    let current = match fs::read_link(directory.join(format!("cix-compose-{name}"))) {
        Ok(target) => target
            .file_name()
            .and_then(|file| file.to_str())
            .and_then(|file| generation_number(file, &prefix)),
        Err(error) if error.kind() == ErrorKind::NotFound => None,
        Err(error) => return Err(error).context("reading composite profile link"),
    };
    Ok(ProfileGenerations { current, paths })
}

fn generation_number(file: &str, prefix: &str) -> Option<u64> {
    let digits = file.strip_prefix(prefix)?.strip_suffix("-link")?;
    if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok()
}

pub(crate) fn set_profile(name: &str, generation: &Path) -> Result<()> {
    if current_generation(name)?.as_deref() == Some(generation) {
        return Ok(());
    }
    let generation = generation.to_string_lossy().into_owned();
    nix_env(&["-p", &profile_text(name), "--set", &generation])
}

pub(crate) fn switch_profile(name: &str, number: u64) -> Result<()> {
    nix_env(&[
        "-p",
        &profile_text(name),
        "--switch-generation",
        &number.to_string(),
    ])
}

fn generation_root_directory(name: &str, generation: &Path) -> Result<PathBuf> {
    let generation_name = generation
        .file_name()
        .context("compose generation has no store-path name")?;
    Ok(Path::new(GC_ROOT_DIRECTORY)
        .join(name)
        .join(generation_name))
}

pub(crate) fn register_generation_gc_roots(
    name: &str,
    generation: &Path,
    manifest: &Manifest,
) -> Result<()> {
    let directory = generation_root_directory(name, generation)?;
    fs::create_dir_all(&directory)
        .with_context(|| format!("creating compose GC-root directory {}", directory.display()))?;
    add_gc_root(&directory.join("generation.root"), generation)?;
    for (service, entry) in &manifest.services {
        add_gc_root(
            &directory.join(format!("{}.root", unit_path(service))),
            Path::new(&entry.store_path),
        )?;
    }
    Ok(())
}

/// Drops the GC roots of a generation that neither the profile nor `active`
/// names, as after a failed `up`.
pub(crate) fn drop_unreferenced_gc_roots(name: &str, generation: &Path) -> Result<()> {
    let referenced = profile_generations(name)?
        .paths
        .values()
        .any(|path| path == generation)
        || active_generation(name)?.as_deref() == Some(generation);
    if referenced {
        return Ok(());
    }
    remove_tree(&generation_root_directory(name, generation)?)?;
    let composite = Path::new(GC_ROOT_DIRECTORY).join(name);
    match fs::remove_dir(&composite) {
        Ok(()) => Ok(()),
        Err(error)
            if matches!(
                error.kind(),
                ErrorKind::NotFound | ErrorKind::DirectoryNotEmpty
            ) =>
        {
            Ok(())
        }
        Err(error) => Err(error).with_context(|| format!("removing {}", composite.display())),
    }
}

fn remove_tree(path: &Path) -> Result<()> {
    match fs::remove_dir_all(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).with_context(|| format!("removing {}", path.display())),
    }
}

fn add_gc_root(link: &Path, store_path: &Path) -> Result<()> {
    let link = link
        .to_str()
        .context("compose GC-root path is not valid UTF-8")?;
    let store_path = store_path
        .to_str()
        .context("compose store path is not valid UTF-8")?;
    nix_store(&["--add-root", link, "--indirect", "--realise", store_path])
}

/// Which profile generations `prune` deletes: all but the newest `keep`, the
/// current one, and the one that is active.
pub(crate) fn generations_to_drop(
    generations: &ProfileGenerations,
    active: Option<&Path>,
    keep: usize,
) -> Vec<u64> {
    let newest = generations
        .paths
        .keys()
        .rev()
        .take(keep)
        .copied()
        .collect::<BTreeSet<_>>();
    generations
        .paths
        .iter()
        .filter(|(number, path)| {
            !newest.contains(number)
                && generations.current != Some(**number)
                && active != Some(path.as_path())
        })
        .map(|(number, _)| *number)
        .collect()
}

pub(crate) struct Pruned {
    pub(crate) generations: usize,
    pub(crate) roots: usize,
}

pub(crate) fn prune_composite(name: &str, keep: usize) -> Result<Pruned> {
    let generations = profile_generations(name)?;
    let active = active_generation(name)?;
    let drop = generations_to_drop(&generations, active.as_deref(), keep);
    if !drop.is_empty() {
        let mut arguments = vec![
            "-p".to_owned(),
            profile_text(name),
            "--delete-generations".to_owned(),
        ];
        arguments.extend(drop.iter().map(u64::to_string));
        nix_env(&arguments.iter().map(String::as_str).collect::<Vec<_>>())?;
    }
    let kept = generations
        .paths
        .iter()
        .filter(|(number, _)| !drop.contains(number))
        .filter_map(|(_, path)| path.file_name().map(|name| name.to_owned()))
        .chain(
            active
                .as_deref()
                .and_then(Path::file_name)
                .map(|name| name.to_owned()),
        )
        .collect::<BTreeSet<_>>();
    let directory = Path::new(GC_ROOT_DIRECTORY).join(name);
    let mut roots = 0;
    if let Ok(entries) = fs::read_dir(&directory) {
        for entry in entries {
            let entry = entry?;
            if !kept.contains(&entry.file_name()) {
                remove_tree(&entry.path())?;
                roots += 1;
            }
        }
    }
    Ok(Pruned {
        generations: drop.len(),
        roots,
    })
}

/// Composites with a profile or GC roots, for `prune` without a name.
pub(crate) fn known_composites() -> Result<Vec<String>> {
    let mut names = BTreeSet::new();
    if let Ok(entries) = fs::read_dir(GC_ROOT_DIRECTORY) {
        for entry in entries {
            if let Some(name) = entry?.file_name().to_str() {
                names.insert(name.to_owned());
            }
        }
    }
    if let Ok(entries) = fs::read_dir(PROFILE_DIRECTORY) {
        for entry in entries {
            let file_name = entry?.file_name();
            let Some(file) = file_name.to_str() else {
                continue;
            };
            if let Some(name) = file.strip_prefix("cix-compose-") {
                if !name.ends_with("-link") {
                    names.insert(name.to_owned());
                }
            }
        }
    }
    Ok(names
        .into_iter()
        .filter(|name| validate_composite_name(name).is_ok())
        .collect())
}

pub(crate) fn validate_composite_name(name: &str) -> Result<()> {
    if name.is_empty()
        || !name.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || b"._-".contains(&byte)
        })
    {
        bail!("invalid composite name {name:?}");
    }
    Ok(())
}

pub(crate) fn require_root(operation: &str) -> Result<()> {
    let output = command("id", &["-u"])?;
    if String::from_utf8_lossy(&output.stdout).trim() != "0" {
        bail!(
            "{operation} manages the system manager, /run/systemd/system, and root profiles; run it as root (for example with sudo)"
        );
    }
    Ok(())
}

pub(crate) fn systemctl(arguments: &[&str]) -> Result<()> {
    command("systemctl", arguments).map(|_| ())
}

pub(crate) fn systemctl_is_active(unit: &str) -> Result<bool> {
    let output = Command::new("systemctl")
        .args(["is-active", "--quiet", unit])
        .output()
        .context("invoking systemctl is-active")?;
    Ok(output.status.success())
}

/// `ActiveState` and `SubState` of each unit, in one call.
pub(crate) fn unit_states(units: &[&str]) -> Result<Vec<(String, String)>> {
    if units.is_empty() {
        return Ok(Vec::new());
    }
    let mut arguments = vec!["show", "--property=ActiveState,SubState"];
    arguments.extend(units);
    let output = command("systemctl", &arguments)?;
    let text = String::from_utf8_lossy(&output.stdout);
    let states = text
        .split("\n\n")
        .map(|block| {
            let value = |key: &str| {
                block
                    .lines()
                    .find_map(|line| line.strip_prefix(key))
                    .unwrap_or_default()
                    .to_owned()
            };
            (value("ActiveState="), value("SubState="))
        })
        .collect::<Vec<_>>();
    if states.len() != units.len() {
        bail!(
            "systemctl show returned {} states for {} units",
            states.len(),
            units.len()
        );
    }
    Ok(states)
}

pub(crate) fn nix_env(arguments: &[&str]) -> Result<()> {
    with_default_profile_fallback("nix-env", arguments)
}

fn nix_store(arguments: &[&str]) -> Result<()> {
    with_default_profile_fallback("nix-store", arguments)
}

fn with_default_profile_fallback(program: &str, arguments: &[&str]) -> Result<()> {
    match command(program, arguments) {
        Err(error)
            if error
                .downcast_ref::<std::io::Error>()
                .is_some_and(|io| io.kind() == ErrorKind::NotFound) =>
        {
            command(
                &format!("/nix/var/nix/profiles/default/bin/{program}"),
                arguments,
            )
            .map(|_| ())
        }
        result => result.map(|_| ()),
    }
}

pub(crate) fn command(program: &str, arguments: &[&str]) -> Result<Output> {
    let output = Command::new(program)
        .args(arguments)
        .output()
        .with_context(|| format!("invoking {program} {}", arguments.join(" ")))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        let message = if stderr.trim().is_empty() {
            stdout.trim()
        } else {
            stderr.trim()
        };
        bail!(
            "{program} {} failed ({}): {message}",
            arguments.join(" "),
            output.status
        );
    }
    Ok(output)
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::symlink;

    use super::*;

    #[test]
    fn profile_generations_ignore_composites_with_a_longer_name() {
        let directory = tempfile::tempdir().unwrap();
        let store = directory.path().join("store");
        for generation in ["one", "two", "other"] {
            fs::create_dir_all(store.join(generation)).unwrap();
        }
        let profiles = directory.path().join("profiles");
        fs::create_dir(&profiles).unwrap();
        symlink(store.join("one"), profiles.join("cix-compose-a-1-link")).unwrap();
        symlink(store.join("two"), profiles.join("cix-compose-a-2-link")).unwrap();
        symlink(store.join("other"), profiles.join("cix-compose-a-2-3-link")).unwrap();
        symlink("cix-compose-a-1-link", profiles.join("cix-compose-a")).unwrap();

        let generations = profile_generations_in(&profiles, "a").unwrap();
        assert_eq!(generations.current, Some(1));
        assert_eq!(
            generations.paths.keys().copied().collect::<Vec<_>>(),
            [1, 2]
        );
        assert_eq!(
            profile_generations_in(&profiles, "a-2").unwrap().current,
            None
        );
    }

    #[test]
    fn prune_keeps_the_newest_the_current_and_the_active_generation() {
        let paths = (1..=6)
            .map(|number| (number, PathBuf::from(format!("/nix/store/g{number}"))))
            .collect::<BTreeMap<_, _>>();
        let generations = ProfileGenerations {
            current: Some(3),
            paths,
        };
        assert_eq!(
            generations_to_drop(&generations, Some(Path::new("/nix/store/g1")), 2),
            [2, 4]
        );
        assert_eq!(
            generations_to_drop(&generations, None, 10),
            Vec::<u64>::new()
        );
        assert_eq!(
            generations_to_drop(&generations, Some(Path::new("/nix/store/g6")), 1),
            [1, 2, 4, 5]
        );
    }
}
