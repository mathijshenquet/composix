use std::process::{self, ExitStatus};

use anyhow::{bail, Result};

use crate::closed_root::{options_for_unit, remove};
use crate::config::ResolvedConfig;
use crate::degradation::warn_degradations;
use crate::manager::{build_app_unit, nonce, run_transient_app, start_scheduled_app};
use crate::runtime::RunOptions;
use crate::target::ResolvedService;
use crate::unit::{UnitDefinition, UnitMode};

pub(crate) fn run_app(target: ResolvedService, options: &RunOptions) -> Result<()> {
    if options.detach {
        bail!("cix run --detach is not valid for manifest kind app; apps run to completion");
    }
    if !options.port.is_empty() {
        bail!("cix run -p/--port is not valid for manifest kind app (D47)");
    }
    let name = format!("cix-run-{}-{}.service", target.name, nonce());
    let definition = settled_app_unit(&target, options, &name)?;
    let status = run_transient_app(&name, options.user, &target.output, &definition)?;
    if let Err(error) = options_for_unit(&name, options.user).and_then(|root| remove(&root)) {
        eprintln!("warning: {error:#}");
    }
    finish_app(status)
}

pub(crate) fn schedule_app(
    target: ResolvedService,
    options: &RunOptions,
    schedule: &str,
) -> Result<()> {
    if schedule.trim().is_empty() {
        bail!("cix run --schedule must not be empty");
    }
    if options.detach {
        bail!("cix run --detach is not valid with --schedule; the timer is already asynchronous");
    }
    if !options.port.is_empty() {
        bail!("cix run -p/--port is not valid for manifest kind app (D47)");
    }
    let name = format!("cix-run-{}-{}.service", target.name, nonce());
    let definition = settled_app_unit(&target, options, &name)?;
    start_scheduled_app(
        &name,
        &target.output,
        &target.name,
        options.user,
        schedule,
        &definition,
    )
}

/// The app's unit with what the host cannot do dropped, decided by a probe unit.
fn settled_app_unit(
    target: &ResolvedService,
    options: &RunOptions,
    unit_name: &str,
) -> Result<UnitDefinition> {
    let config = ResolvedConfig::resolve(&target.service, &options.env, &[])?;
    let build = |mode| {
        build_app_unit(
            &target.output,
            &target.name,
            &target.service,
            &config,
            mode,
            unit_name,
        )
    };
    let definition = build(if options.user {
        UnitMode::UserFull
    } else {
        UnitMode::System
    })?;
    warn_degradations(&definition.degradations);
    let settled =
        crate::preflight::settle(options.user, definition, &|| build(UnitMode::UserDegraded))?;
    Ok(settled.definition)
}

fn finish_app(status: ExitStatus) -> Result<()> {
    if status.success() {
        return Ok(());
    }
    process::exit(status.code().unwrap_or(1));
}
