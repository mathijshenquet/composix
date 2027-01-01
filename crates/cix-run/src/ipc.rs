//! Shared-memory projection (CIP-115 §3.6).
//!
//! POSIX shared memory (`/dev/shm`) and System V IPC are private to each
//! service. A compose `shm.group` replaces both with the group's: its tmpfs on
//! `/dev/shm` and its IPC namespace.

use crate::spec::Service;
use crate::unit::{UnitCompileOptions, UnitDegradation, UnitMode};

pub(crate) fn add_properties(
    properties: &mut Vec<(String, String)>,
    degradations: &mut Vec<UnitDegradation>,
    service: &Service,
    mode: UnitMode,
    options: &UnitCompileOptions,
) -> anyhow::Result<()> {
    if let Some(group) = &options.shm_group {
        properties.push((
            "BindPaths".into(),
            format!("{}:/dev/shm", group.directory.display()),
        ));
        properties.push((
            "IPCNamespacePath".into(),
            group.ipc_namespace.display().to_string(),
        ));
        return Ok(());
    }
    // Bytes, because tmpfs and systemd read size suffixes differently.
    let shm = match service.shm.as_deref().map(cix_manifest::parse_size_bytes) {
        Some(size) => format!("/dev/shm:mode=1777,nosuid,nodev,size={}", size?),
        None => "/dev/shm:mode=1777,nosuid,nodev".into(),
    };
    if mode == UnitMode::UserDegraded {
        // Both need a mount or IPC namespace, which this mode has none of.
        for (property, value) in [("TemporaryFileSystem", shm.as_str()), ("PrivateIPC", "yes")] {
            degradations.push(UnitDegradation {
                property: format!("{property}={value}"),
                reason: "the degraded user mode has no namespaces; this service shares the host's shared memory".into(),
            });
        }
        return Ok(());
    }
    properties.push(("TemporaryFileSystem".into(), shm));
    properties.push(("PrivateIPC".into(), "yes".into()));
    Ok(())
}
