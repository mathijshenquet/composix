//! Two composites can give a service the same unit name, and so the same user and
//! directories: `a-b` with `c`, and `a` with `b/c`.

use std::{collections::BTreeMap, path::Path};

use anyhow::{bail, Result};

use crate::{activation::load_manifest, directory_segment, host};

const KEPT_DATA: [[&str; 2]; 2] = [
    ["/var/lib/private", "/var/lib"],
    ["/var/log/private", "/var/log"],
];

fn directory_name(composite: &str, service: &str) -> String {
    format!("cix-{composite}-{}", directory_segment(service))
}

/// Every directory name in the history of the other composites, with its composite.
pub(crate) fn taken(composite: &str) -> Result<BTreeMap<String, String>> {
    let mut taken = BTreeMap::new();
    for other in host::known_composites()? {
        if other == composite {
            continue;
        }
        // One that another version of cix wrote must not stop every `cix up` on the host.
        let skipped = |error| {
            eprintln!("warning: not comparing names with composite {other}: {error:#}");
        };
        let generations = host::history(&other).map_err(skipped).unwrap_or_default();
        for generation in generations {
            let Ok(manifest) = load_manifest(&generation).map_err(skipped) else {
                continue;
            };
            for service in manifest.services.keys() {
                taken.insert(directory_name(&other, service), other.clone());
            }
        }
    }
    Ok(taken)
}

/// Also after a `down`: the next composite of that name would start with the data of the first.
pub(crate) fn refuse_taken<'a>(
    composite: &str,
    services: impl IntoIterator<Item = &'a String>,
    taken: &BTreeMap<String, String>,
) -> Result<()> {
    for service in services {
        let name = directory_name(composite, service);
        if let Some(other) = taken.get(&name) {
            bail!(
                "services.{service}: its unit and directories would be named {name}, which composite {other} uses; rename one of them, or remove {other} and its data with: cix down {other} --purge && cix prune {other} --keep 0"
            );
        }
    }
    Ok(())
}

/// cix used to name the directory of `my-api` with the `\x2d` of its unit, which systemd, by
/// version, read as a hyphen or not. Such a service would now start without its data.
pub(crate) fn refuse_data_under_an_old_name<'a>(
    root: &Path,
    composite: &str,
    services: impl IntoIterator<Item = &'a String> + Clone,
    taken: &BTreeMap<String, String>,
) -> Result<()> {
    let own = services
        .clone()
        .into_iter()
        .map(|service| directory_name(composite, service))
        .collect::<Vec<_>>();
    let is_directory =
        |path: &Path| std::fs::symlink_metadata(path).is_ok_and(|metadata| metadata.is_dir());
    for service in services.into_iter().filter(|name| name.contains('-')) {
        let new = directory_name(composite, service);
        let mut moves = Vec::new();
        for parents in KEPT_DATA {
            for (old, parent) in ["-", "\\x2d"]
                .iter()
                .flat_map(|hyphen| parents.map(|parent| (new.replace('+', hyphen), parent)))
            {
                let parent = root.join(parent.trim_start_matches('/'));
                let (from, to) = (parent.join(&old), parent.join(&new));
                if !own.contains(&old)
                    && !taken.contains_key(&old)
                    && is_directory(&from)
                    && !is_directory(&to)
                {
                    moves.push(format!("mv '{}' '{}'", from.display(), to.display()));
                }
            }
        }
        if !moves.is_empty() {
            bail!(
                "services.{service}: its data is under the name that an older cix used; stop the service and move it with: {}",
                moves.join(" && ")
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn services(names: &[&str]) -> Vec<String> {
        names.iter().map(ToString::to_string).collect()
    }

    #[test]
    fn a_name_of_another_composite_is_refused() {
        let taken = BTreeMap::from([(directory_name("a-b", "c"), "a-b".to_owned())]);
        let error = refuse_taken("a", &services(&["b/c"]), &taken).unwrap_err();
        assert!(error.to_string().contains("which composite a-b uses"));
        refuse_taken("a", &services(&["b-c", "c"]), &taken).unwrap();
    }

    #[test]
    fn old_data_is_named_in_both_spellings_and_never_that_of_another() {
        let root = tempfile::tempdir().unwrap();
        let check = |names: &[&str], taken: &BTreeMap<_, _>| {
            refuse_data_under_an_old_name(root.path(), "a", &services(names), taken)
                .map_err(|error| error.to_string())
        };
        let create = |path: &str| std::fs::create_dir_all(root.path().join(path)).unwrap();
        create("var/lib/private/cix-a-my-api");
        create(r"var/log/private/cix-a-my\x2dapi");

        let error = check(&["my-api"], &BTreeMap::new()).unwrap_err();
        assert!(error.contains("var/lib/private/cix-a-my-api' '"), "{error}");
        assert!(
            error.contains(r"var/log/private/cix-a-my\x2dapi' '"),
            "{error}"
        );

        create("var/log/private/cix-a-my+api");
        let other = BTreeMap::from([("cix-a-my-api".to_owned(), "a-my".to_owned())]);
        check(&["my-api"], &other).unwrap();
        check(&["my-api", "my/api"], &BTreeMap::new()).unwrap();
    }
}
