//! Host-side state of composites: the locks, the `active` generation, its
//! history and GC roots, and the commands cix runs against the host.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File},
    io::{ErrorKind, Write},
    path::{Path, PathBuf},
    process::{Command, Output},
    time::Duration,
};

use anyhow::{bail, Context, Result};

use crate::{generation::Manifest, unit_path};

const PROFILE_DIRECTORY: &str = "/nix/var/nix/profiles";
pub(crate) const STATE_DIRECTORY: &str = "/var/lib/cix-compose";
const GC_ROOT_DIRECTORY: &str = "/var/lib/cix-compose/gcroots";
const LOCK_PATH: &str = "/run/cix-compose.lock";

const COMPOSITE_LOCK_DIRECTORY: &str = "/run/cix-compose";

/// An exclusive `flock`. The kernel drops it when the process dies, so a killed
/// run never wedges one.
///
/// Three kinds, always taken in this order: a composite's lock for the whole
/// of a command on it, the host lock only while links, records and shared
/// state change, so that one composite's wait for its services holds up no
/// other composite, and a service's lock for the record of its instances
/// (CIP-116). Nothing waits for a systemd job while it holds a service lock,
/// and the instance hooks only ever try the composite lock.
pub(crate) struct Lock {
    file: File,
    path: PathBuf,
    /// For a composite's lock: on release it completes a handover that a hook
    /// could not, because this lock was taken (CIP-116).
    composite: Option<String>,
}

impl Drop for Lock {
    fn drop(&mut self) {
        if let Some(name) = self.composite.take() {
            let _ = self.file.unlock();
            crate::activation::complete_after_release(&name);
        }
    }
}

impl Lock {
    pub(crate) fn host() -> Result<Self> {
        Self::acquire(PathBuf::from(LOCK_PATH), "another cix operation")
    }

    pub(crate) fn composite(name: &str) -> Result<Self> {
        let mut lock = Self::acquire(
            composite_lock_path(name)?,
            &format!("another cix operation on {name}"),
        )?;
        lock.composite = Some(name.to_owned());
        Ok(lock)
    }

    /// The composite's lock if nobody holds it, without waiting.
    /// The composite lock for completing a handover. Its release completes nothing more:
    /// a commit that fails would otherwise be tried again at every release.
    pub(crate) fn try_composite(name: &str) -> Result<Option<Self>> {
        let path = composite_lock_path(name)?;
        let file = open_lock(&path)?;
        match file.try_lock() {
            Ok(()) => Ok(Some(Self {
                file,
                path,
                composite: None,
            })),
            Err(fs::TryLockError::WouldBlock) => Ok(None),
            Err(fs::TryLockError::Error(error)) => {
                Err(error).with_context(|| format!("locking {}", path.display()))
            }
        }
    }

    /// The lock of the record of a service's instances, in `directory`.
    pub(crate) fn service(directory: &Path, file: &str) -> Result<Self> {
        fs::create_dir_all(directory)
            .with_context(|| format!("creating {}", directory.display()))?;
        let path = directory.join(file);
        let file = open_lock(&path)?;
        file.lock()
            .with_context(|| format!("waiting for lock {}", path.display()))?;
        Ok(Self {
            file,
            path,
            composite: None,
        })
    }

    fn acquire(path: PathBuf, holder: &str) -> Result<Self> {
        let file = open_lock(&path)?;
        match file.try_lock() {
            Ok(()) => {}
            Err(fs::TryLockError::WouldBlock) => {
                eprintln!("waiting for {holder} to finish (lock {})", path.display());
                file.lock()
                    .with_context(|| format!("waiting for lock {}", path.display()))?;
            }
            Err(fs::TryLockError::Error(error)) => {
                return Err(error).with_context(|| format!("locking {}", path.display()))
            }
        }
        Ok(Self {
            file,
            path,
            composite: None,
        })
    }

    /// Runs `wait` without holding this lock, and takes it again afterwards.
    pub(crate) fn released<T>(&self, wait: impl FnOnce() -> T) -> Result<T> {
        self.file
            .unlock()
            .with_context(|| format!("unlocking {}", self.path.display()))?;
        let result = wait();
        self.file
            .lock()
            .with_context(|| format!("taking lock {} again", self.path.display()))?;
        Ok(result)
    }
}

fn composite_lock_path(name: &str) -> Result<PathBuf> {
    fs::create_dir_all(COMPOSITE_LOCK_DIRECTORY)
        .with_context(|| format!("creating {COMPOSITE_LOCK_DIRECTORY}"))?;
    Ok(Path::new(COMPOSITE_LOCK_DIRECTORY).join(format!("{name}.lock")))
}

fn open_lock(path: &Path) -> Result<File> {
    File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)
        .with_context(|| format!("opening lock {}", path.display()))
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

fn profile_text(name: &str) -> String {
    Path::new(PROFILE_DIRECTORY)
        .join(format!("cix-compose-{name}"))
        .to_string_lossy()
        .into_owned()
}

fn history_path(name: &str) -> PathBuf {
    composite_directory(name).join("generations")
}

/// The generations of composite `name` in the order they became active,
/// oldest first, ending at `active` when one is. Rollback reads this, not the
/// Nix profile, which `nix-collect-garbage -d` trims; without a file it is
/// filled once from the profile. Lines that name no generation of this
/// composite are skipped.
pub(crate) fn history(name: &str) -> Result<Vec<PathBuf>> {
    let path = history_path(name);
    let recorded = match fs::read(&path) {
        Ok(bytes) => String::from_utf8_lossy(&bytes)
            .lines()
            .map(PathBuf::from)
            .collect(),
        Err(error) if error.kind() == ErrorKind::NotFound => profile_generations(name)?,
        Err(error) => return Err(error).with_context(|| format!("reading {}", path.display())),
    };
    let mut generations = recorded
        .into_iter()
        .filter(|generation| is_generation_of(name, generation))
        .collect::<Vec<_>>();
    if let Some(active) = active_generation(name)? {
        match generations
            .iter()
            .rposition(|generation| *generation == active)
        {
            Some(last) => generations.truncate(last + 1),
            None => generations.push(active),
        }
    }
    Ok(generations)
}

fn is_generation_of(name: &str, generation: &Path) -> bool {
    generation.parent() == Some(Path::new("/nix/store"))
        && generation
            .file_name()
            .and_then(|file| file.to_str())
            .is_some_and(|file| file.ends_with(&format!("-cix-compose-{name}-generation")))
        && generation.is_dir()
}

/// The generations of the profile `cix-compose-<name>`, oldest first, as an
/// older cix recorded them.
fn profile_generations(name: &str) -> Result<Vec<PathBuf>> {
    let prefix = format!("cix-compose-{name}-");
    let mut numbered = BTreeMap::new();
    let Ok(entries) = fs::read_dir(PROFILE_DIRECTORY) else {
        return Ok(Vec::new());
    };
    for entry in entries {
        let entry = entry?;
        let number = entry.file_name().to_str().and_then(|file| {
            file.strip_prefix(&prefix)?
                .strip_suffix("-link")?
                .parse::<u64>()
                .ok()
        });
        if let (Some(number), Ok(path)) = (number, fs::canonicalize(entry.path())) {
            numbered.insert(number, path);
        }
    }
    Ok(numbered.into_values().collect())
}

fn write_history(name: &str, generations: &[PathBuf]) -> Result<()> {
    let text = generations
        .iter()
        .map(|generation| format!("{}\n", generation.display()))
        .collect::<String>();
    write_durably(&history_path(name), text.as_bytes())
}

/// The generation that `active` names, else the newest one: what `down
/// --purge` and `clean` manage for a composite that is down.
pub(crate) fn active_or_latest_generation(name: &str) -> Result<Option<PathBuf>> {
    Ok(history(name)?.pop())
}

/// The index of the newest generation before the last one of `generations`
/// whose path differs from it: where a rollback goes.
pub(crate) fn rollback_target(generations: &[PathBuf]) -> Option<usize> {
    let (last, earlier) = generations.split_last()?;
    earlier.iter().rposition(|path| path != last)
}

/// Writes `history`, which ends at `generation`, and makes `generation`
/// active; then points the Nix profile at it for operators who look there.
/// The store is synced first, so that a power cut cannot leave `active` on
/// files that never reached the disk.
pub(crate) fn commit_active(name: &str, generation: &Path, history: &[PathBuf]) -> Result<()> {
    command("sync", &["-f", "/nix/store"])?;
    fs::create_dir_all(composite_directory(name))
        .with_context(|| format!("creating {}", composite_directory(name).display()))?;
    write_history(name, history)?;
    add_gc_root(&active_path(name), generation)?;
    command("sync", &["-f", STATE_DIRECTORY])?;
    let generation = generation.to_string_lossy();
    if let Err(error) = nix_env(&["-p", &profile_text(name), "--set", &generation]) {
        eprintln!(
            "warning: could not point the profile {} at {generation}: {error:#}",
            profile_text(name)
        );
    }
    Ok(())
}

/// Replaces `path` with `contents` so that a power cut leaves either the old
/// or the new file, never an empty one.
pub(crate) fn write_durably(path: &Path, contents: &[u8]) -> Result<()> {
    let parent = path
        .parent()
        .context("state file has no parent directory")?;
    fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
    let mut temporary = tempfile::NamedTempFile::new_in(parent)
        .with_context(|| format!("creating a temporary file in {}", parent.display()))?;
    temporary.write_all(contents)?;
    temporary.as_file().sync_all()?;
    temporary
        .persist(path)
        .with_context(|| format!("saving {}", path.display()))?;
    fs::File::open(parent)?.sync_all()?;
    Ok(())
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
    // `cix activate` comes here for the whole history at every boot, and each root costs a process.
    let root = |name: String, path: &Path| {
        let link = directory.join(name);
        if fs::read_link(&link).is_ok_and(|target| target == path) && path.exists() {
            return Ok(());
        }
        add_gc_root(&link, path)
    };
    root("generation.root".into(), generation)?;
    for (service, entry) in &manifest.services {
        root(
            format!("{}.root", unit_path(service)),
            Path::new(&entry.store_path),
        )?;
    }
    for path in unit_store_paths(generation, &directory)? {
        root(unit_root_name(&path), &path)?;
    }
    Ok(())
}

fn unit_root_name(path: &Path) -> String {
    let name = path.file_name().unwrap_or_default();
    format!("{}.root", name.to_string_lossy())
}

/// The store paths that the units of `generation` name and `directory` has no root for, such
/// as the cix that runs their helpers. Nix does not know them: `nix store add-path` records no references.
fn unit_store_paths(generation: &Path, directory: &Path) -> Result<BTreeSet<PathBuf>> {
    let units = generation.join("units");
    let mut paths = BTreeSet::new();
    for entry in fs::read_dir(&units).with_context(|| format!("reading {}", units.display()))? {
        let path = entry?.path();
        let text =
            fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
        paths.extend(cix_common::store_paths(&text));
    }
    paths.retain(|path| !path.exists() || !directory.join(unit_root_name(path)).is_symlink());
    if paths.is_empty() {
        return Ok(paths);
    }
    // A unit can also name a path that is not in the store, and that cannot be kept.
    let mut arguments = vec!["--check-validity", "--print-invalid"];
    arguments.extend(paths.iter().filter_map(|path| path.to_str()));
    let output = with_default_profile_fallback("nix-store", &arguments)?;
    for invalid in String::from_utf8_lossy(&output.stdout).lines() {
        paths.remove(Path::new(invalid));
    }
    Ok(paths)
}

/// Drops the GC roots of a generation that neither the history, `active`, nor
/// `in_use` (what is linked or an open change names) still needs, as after a
/// failed first `up`.
pub(crate) fn drop_unreferenced_gc_roots(
    name: &str,
    generation: &Path,
    in_use: &BTreeSet<PathBuf>,
) -> Result<()> {
    if in_use.contains(generation)
        || history(name)?.iter().any(|path| path == generation)
        || active_generation(name)?.as_deref() == Some(generation)
    {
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

/// The history `prune` keeps: the newest `keep` entries, and every entry that
/// names a generation in `protected`.
pub(crate) fn pruned_history(
    generations: &[PathBuf],
    protected: &BTreeSet<PathBuf>,
    keep: usize,
) -> Vec<PathBuf> {
    let first_kept = generations.len().saturating_sub(keep);
    generations
        .iter()
        .enumerate()
        .filter(|(index, path)| *index >= first_kept || protected.contains(*path))
        .map(|(_, path)| path.clone())
        .collect()
}

pub(crate) struct Pruned {
    pub(crate) generations: usize,
    pub(crate) roots: usize,
}

/// Shortens the history to the newest `keep` generations and drops the GC
/// roots of every other one, never of `active` or of one in `in_use`.
pub(crate) fn prune_composite(
    name: &str,
    keep: usize,
    in_use: &BTreeSet<PathBuf>,
) -> Result<Pruned> {
    let generations = history(name)?;
    let mut protected = in_use.clone();
    protected.extend(active_generation(name)?);
    let kept = pruned_history(&generations, &protected, keep);
    if kept.len() != generations.len() {
        write_history(name, &kept)?;
    }
    if Path::new(&profile_text(name)).exists() {
        nix_env(&["-p", &profile_text(name), "--delete-generations", "old"])?;
    }
    let kept_names = kept
        .iter()
        .chain(&protected)
        .filter_map(|path| path.file_name().map(ToOwned::to_owned))
        .collect::<BTreeSet<_>>();
    let directory = Path::new(GC_ROOT_DIRECTORY).join(name);
    let mut roots = 0;
    if let Ok(entries) = fs::read_dir(&directory) {
        for entry in entries {
            let entry = entry?;
            if !kept_names.contains(&entry.file_name()) {
                remove_tree(&entry.path())?;
                roots += 1;
            }
        }
    }
    Ok(Pruned {
        generations: generations.len() - kept.len(),
        roots,
    })
}

/// Composites with GC roots or state, for `prune` without a name.
pub(crate) fn known_composites() -> Result<Vec<String>> {
    let mut names = BTreeSet::new();
    for directory in [GC_ROOT_DIRECTORY, STATE_DIRECTORY] {
        if let Ok(entries) = fs::read_dir(directory) {
            for entry in entries {
                let entry = entry?;
                if let (true, Some(name)) = (entry.path().is_dir(), entry.file_name().to_str()) {
                    names.insert(name.to_owned());
                }
            }
        }
    }
    Ok(names
        .into_iter()
        .filter(|name| name != "gcroots" && validate_composite_name(name).is_ok())
        .collect())
}

/// Whether this is NixOS with `users.mutableUsers = false`, read from the
/// description of users and groups that its activation script applies.
pub(crate) fn users_are_immutable() -> bool {
    let Ok(script) = fs::read_to_string("/run/current-system/activate") else {
        return false;
    };
    script
        .split_whitespace()
        .find(|word| word.starts_with("/nix/store/") && word.ends_with("-users-groups.json"))
        .and_then(|path| fs::read(path).ok())
        .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
        .is_some_and(|value| value["mutableUsers"] == false)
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

/// The named properties of each unit, in one `systemctl show` call.
pub(crate) fn unit_properties(
    units: &[&str],
    properties: &[&str],
) -> Result<Vec<BTreeMap<String, String>>> {
    if units.is_empty() {
        return Ok(Vec::new());
    }
    let selection = format!("--property={}", properties.join(","));
    let mut arguments = vec!["show", selection.as_str()];
    arguments.extend(units);
    let output = command("systemctl", &arguments)?;
    let text = String::from_utf8_lossy(&output.stdout);
    let blocks = text
        .split("\n\n")
        .map(|block| {
            block
                .lines()
                .filter_map(|line| line.split_once('='))
                .map(|(key, value)| (key.to_owned(), value.to_owned()))
                .collect::<BTreeMap<_, _>>()
        })
        .collect::<Vec<_>>();
    if blocks.len() != units.len() {
        bail!(
            "systemctl show returned {} blocks for {} units",
            blocks.len(),
            units.len()
        );
    }
    Ok(blocks)
}

/// The queued jobs of `units`, as job id and unit.
pub(crate) fn jobs_of(units: &BTreeSet<String>) -> Result<Vec<(String, String)>> {
    let output = command("systemctl", &["list-jobs", "--no-legend", "--plain"])?;
    Ok(String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| {
            let mut words = line.split_whitespace();
            let id = words.next()?;
            let unit = words.next()?;
            units
                .contains(unit)
                .then(|| (id.to_owned(), unit.to_owned()))
        })
        .collect())
}

/// A systemd time span such as `100ms`, `3s` or `1min 30s`.
pub(crate) fn parse_time_span(text: &str) -> Option<Duration> {
    let mut total = Duration::ZERO;
    for word in text.split_whitespace() {
        let split = word.find(|c: char| !c.is_ascii_digit() && c != '.')?;
        let (number, unit) = word.split_at(split);
        let number = number.parse::<f64>().ok()?;
        let seconds = match unit {
            "us" | "usec" => 1e-6,
            "ms" | "msec" => 1e-3,
            "s" | "sec" => 1.0,
            "min" => 60.0,
            "h" => 3600.0,
            "d" => 86_400.0,
            _ => return None,
        };
        total += Duration::from_secs_f64(number * seconds);
    }
    Some(total)
}

pub(crate) fn nix_env(arguments: &[&str]) -> Result<()> {
    with_default_profile_fallback("nix-env", arguments).map(|_| ())
}

pub(crate) fn nix_store(arguments: &[&str]) -> Result<()> {
    with_default_profile_fallback("nix-store", arguments).map(|_| ())
}

fn with_default_profile_fallback(program: &str, arguments: &[&str]) -> Result<Output> {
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
        }
        result => result,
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
    use super::*;

    #[test]
    fn rollback_goes_to_the_version_that_was_active_before() {
        let path = |name: &str| PathBuf::from(format!("/nix/store/{name}"));
        assert_eq!(
            rollback_target(&[path("g1"), path("g2"), path("g2")]),
            Some(0)
        );
        assert_eq!(
            rollback_target(&[path("g0"), path("g1"), path("g2"), path("g1")]),
            Some(2)
        );
        assert_eq!(rollback_target(&[path("g1")]), None);
        assert_eq!(rollback_target(&[]), None);
    }

    #[test]
    fn time_spans_parse_as_systemd_prints_them() {
        assert_eq!(parse_time_span("100ms"), Some(Duration::from_millis(100)));
        assert_eq!(parse_time_span("1min 30s"), Some(Duration::from_secs(90)));
        assert_eq!(parse_time_span("0"), None);
        assert_eq!(parse_time_span("infinity"), None);
    }

    #[test]
    fn prune_keeps_the_newest_and_every_protected_generation() {
        let history = (1..=6)
            .map(|number| PathBuf::from(format!("/nix/store/g{number}")))
            .collect::<Vec<_>>();
        let protected = BTreeSet::from([history[0].clone(), history[2].clone()]);
        assert_eq!(
            pruned_history(&history, &protected, 2),
            [&history[0], &history[2], &history[4], &history[5]].map(Clone::clone)
        );
        assert_eq!(pruned_history(&history, &BTreeSet::new(), 10), history);
        assert_eq!(
            pruned_history(&history, &BTreeSet::new(), 0),
            Vec::<PathBuf>::new()
        );
    }
}
