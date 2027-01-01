use std::path::Path;
use std::process::{self, ExitStatus};

use anyhow::{bail, Result};

use crate::capabilities::HostCapabilities;
use crate::config::ResolvedConfig;
use crate::degradation::warn_degradations;
use crate::manager::{
    app_unit_options, current_uid, host_capabilities, nonce, prepared_root,
    run_transient_foreground,
};
use crate::shell::{resolve_program, resolve_shell, ShellSource};
use crate::target::{resolve_service, InstallableResolver};
use crate::unit::{build_unit_with_options, UnitCompileOptions, UnitDefinition, UnitMode};

pub struct DebugOptions {
    pub installable: String,
    pub env: Vec<String>,
    pub user: bool,
    pub command: Vec<String>,
}

pub fn debug(options: DebugOptions, resolver: &dyn InstallableResolver) -> Result<()> {
    if !options.user && current_uid()? != 0 {
        bail!(
            "cix debug targets the system manager and must run as root; retry with sudo, or pass --user for explicitly degraded dev mode"
        );
    }
    if options.user {
        eprintln!(
            "warning: cix debug --user is degraded development mode; it does not provide the full system-manager sandbox or DynamicUser identity"
        );
    }

    let target = resolve_service(resolver, &options.installable)?;
    let mut config = ResolvedConfig::resolve_debug(&target.service, &options.env)?;
    config.env = config.item_environment(&target.output)?;
    if !target.service.listeners.is_empty() {
        eprintln!("note: declared listeners are not bound in cix debug; debug commands inherit no listener file descriptors");
    }

    let interactive = options.command.is_empty();
    let argv = if interactive {
        let shell = resolve_shell(&config.env)?;
        let source = match shell.source {
            ShellSource::ServicePath => "service PATH",
            ShellSource::OperatorPath => "operator fallback PATH",
        };
        eprintln!("cix debug: using shell {} ({source})", shell.path.display());
        vec![store_program(&shell.path)?]
    } else {
        let mut command = options.command;
        command[0] = store_program(&resolve_program(&command[0], &config.env)?)?;
        command
    };

    if options.user {
        eprintln!(
            "=== cix debug: degraded service sandbox; service={}; identity=caller (--user) ===",
            target.name
        );
    } else {
        eprintln!(
            "=== cix debug: full service sandbox; service={}; identity=service DynamicUser ===",
            target.name
        );
    }

    let mode = if options.user {
        UnitMode::UserFull
    } else {
        UnitMode::System
    };
    let name = debug_name(&target.name);
    let root = prepared_root(&name, options.user)?;
    let mut unit_options = app_unit_options(&target.name);
    unit_options.naming.unit = name.clone();
    unit_options.closed_root = Some(root.clone());
    let build = |mode: UnitMode, capabilities: &HostCapabilities| {
        debug_definition(
            &target.output,
            &target.name,
            &target.service,
            &config,
            mode,
            argv.clone(),
            &unit_options,
            capabilities,
        )
    };
    let baseline = build(mode, &HostCapabilities::all_supported())?;
    let definition = build(mode, &host_capabilities(mode, &baseline.properties)?)?;
    warn_degradations(&definition.degradations);
    let settled = crate::preflight::settle(options.user, definition, &|| {
        build(UnitMode::UserDegraded, &HostCapabilities::all_supported())
    })?;
    let status = run_transient_foreground(&name, options.user, &settled.definition, interactive);
    if let Err(error) = crate::closed_root::remove(&root) {
        eprintln!("warning: {error:#}");
    }
    finish(status?)
}

/// An app's unit around the debug command: it runs once and is never restarted.
#[allow(clippy::too_many_arguments)]
fn debug_definition(
    output: &std::path::Path,
    service_name: &str,
    service: &crate::spec::Service,
    config: &ResolvedConfig,
    mode: UnitMode,
    argv: Vec<String>,
    options: &UnitCompileOptions,
    capabilities: &HostCapabilities,
) -> Result<UnitDefinition> {
    let mut definition = build_unit_with_options(
        output,
        service_name,
        service,
        config,
        mode,
        options,
        capabilities,
    )?;
    definition.override_argv(argv);
    Ok(definition)
}

/// The path of a program in the store: of the files of the host a closed root has only those.
/// Links are followed one at a time, since a program can depend on the name it is called by.
fn store_program(program: &Path) -> Result<String> {
    let mut path = program.to_owned();
    for _ in 0..40 {
        if let (Some(directory), Some(name)) = (path.parent(), path.file_name()) {
            path = std::fs::canonicalize(directory)?.join(name);
        }
        if path.starts_with("/nix/store") {
            return Ok(path.to_string_lossy().into_owned());
        }
        let Ok(target) = std::fs::read_link(&path) else {
            break;
        };
        path = path.parent().unwrap_or(Path::new("/")).join(target);
    }
    bail!(
        "{} is not in /nix/store, and the root of a service has no other files of the host; name a program of the item or a store path",
        program.display()
    )
}

fn debug_name(service: &str) -> String {
    format!("cix-debug-{service}-{}.service", nonce())
}

fn finish(status: ExitStatus) -> Result<()> {
    if status.success() {
        return Ok(());
    }
    process::exit(status.code().unwrap_or(1));
}

#[cfg(test)]
mod tests {
    use crate::spec::Spec;

    use super::*;

    #[test]
    fn debug_runs_an_app_unit_that_overrides_only_the_entrypoint() {
        let spec = Spec::from_slice(
            br#"{
                "cixManifest": 0,
                "start": ["/nix/store/00000000000000000000000000000000-web/bin/server", "--serve"],
                "env": {"PATH": {"default": "/nix/store/11111111111111111111111111111111-shell/bin"}},
                "dirs": {"state": ["/var/lib/web"]}
            }"#,
        )
        .unwrap();
        let service = spec.select_service(None).unwrap().1;
        let config = ResolvedConfig::resolve_debug(service, &[]).unwrap();
        let output = Path::new("/nix/store/00000000000000000000000000000000-web");
        let normal = build_unit_with_options(
            output,
            "web",
            service,
            &config,
            UnitMode::System,
            &app_unit_options("web"),
            &HostCapabilities::all_supported(),
        )
        .unwrap();
        let debug = debug_definition(
            output,
            "web",
            service,
            &config,
            UnitMode::System,
            vec!["/bin/sh".into(), "-c".into(), "id".into()],
            &app_unit_options("web"),
            &HostCapabilities::all_supported(),
        )
        .unwrap();

        assert_eq!(debug.properties, normal.properties);
        assert!(
            !debug
                .properties
                .iter()
                .any(|(name, _)| name.starts_with("Restart")),
            "a debug command never restarts: {:?}",
            debug.properties
        );
        assert_eq!(debug.environment, normal.environment);
        assert_eq!(
            debug.argv,
            ["/bin/sh".to_owned(), "-c".to_owned(), "id".to_owned()]
        );
        let expected = normal.text.replace(
            "ExecStart=\"/nix/store/00000000000000000000000000000000-web/bin/server\" \"--serve\"",
            "ExecStart=\"/bin/sh\" \"-c\" \"id\"",
        );
        assert_eq!(debug.text, expected);
    }

    #[test]
    fn debug_projects_the_item_bin_default() {
        let spec = Spec::from_slice(
            br#"{
                "cixManifest": 0,
                "start": ["bin/app"],
                "env": {"PATH": {"default": "bin"}}
            }"#,
        )
        .unwrap();
        let service = spec.select_service(None).unwrap().1;
        let output = Path::new("/nix/store/00000000000000000000000000000000-app");
        let mut config = ResolvedConfig::resolve_debug(service, &[]).unwrap();
        config.env = config.item_environment(output).unwrap();
        let definition = debug_definition(
            output,
            "app",
            service,
            &config,
            UnitMode::System,
            vec![output.join("bin/app").to_string_lossy().into_owned()],
            &app_unit_options("app"),
            &HostCapabilities::all_supported(),
        )
        .unwrap();

        assert!(definition.environment.contains(&(
            "PATH".into(),
            output.join("bin").to_string_lossy().into_owned(),
        )));
    }
}
