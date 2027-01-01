use std::process::{self, ExitStatus};

use anyhow::{bail, Result};

use crate::config::ResolvedConfig;
use crate::degradation::warn_degradations;
use crate::manager::{build_app_unit, nonce, run_transient_app, start_scheduled_app};
use crate::runtime::RunOptions;
use crate::target::ResolvedService;
use crate::unit::UnitMode;

pub(crate) fn run_app(target: ResolvedService, options: &RunOptions) -> Result<()> {
    if options.detach {
        bail!("cix run --detach is not valid for manifest kind app; apps run to completion");
    }
    if !options.port.is_empty() {
        bail!("cix run -p/--port is not valid for manifest kind app (D47)");
    }
    let config = ResolvedConfig::resolve(&target.service, &options.env, &[])?;
    let mode = if options.user {
        UnitMode::UserFull
    } else {
        UnitMode::System
    };
    let definition = build_app_unit(
        &target.output,
        &target.name,
        &target.service,
        &config,
        mode,
        options.closed_root,
        &format!("cix-run-{}-app.service", target.name),
    )?;
    warn_degradations(&definition.degradations);
    let settled = crate::preflight::settle(options.user, definition, &|| {
        build_app_unit(
            &target.output,
            &target.name,
            &target.service,
            &config,
            UnitMode::UserDegraded,
            options.closed_root,
            &format!("cix-run-{}-app.service", target.name),
        )
    })?;
    let name = format!("cix-run-{}-{}.service", target.name, nonce());
    finish_app(run_transient_app(
        &name,
        options.user,
        &target.output,
        &settled.definition,
    )?)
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
    let config = ResolvedConfig::resolve(&target.service, &options.env, &[])?;
    let mode = if options.user {
        UnitMode::UserFull
    } else {
        UnitMode::System
    };
    let definition = build_app_unit(
        &target.output,
        &target.name,
        &target.service,
        &config,
        mode,
        options.closed_root,
        &format!("cix-run-{}-scheduled.service", target.name),
    )?;
    warn_degradations(&definition.degradations);
    start_scheduled_app(
        &target.output,
        &target.name,
        options.user,
        schedule,
        &definition,
    )
}

fn finish_app(status: ExitStatus) -> Result<()> {
    if status.success() {
        return Ok(());
    }
    process::exit(status.code().unwrap_or(1));
}
