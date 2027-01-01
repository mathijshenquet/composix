use std::{
    collections::BTreeMap,
    fmt::Write as _,
    path::Path,
    process::{Command, Output},
};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};

#[derive(Debug, Deserialize)]
struct ListedUnit {
    unit: String,
    active: String,
    sub: String,
    description: String,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct PsRow {
    pub manager: String,
    pub composite: String,
    pub service: String,
    pub unit: String,
    pub state: String,
    pub result: String,
    pub description: String,
    /// The store path of the item that runs: its version.
    pub item: Option<String>,
    /// Since when it is in this state, in UTC.
    pub since: Option<String>,
    /// How often systemd restarted it by itself since its last start.
    pub restarts: Option<u32>,
    /// What its item claims and its compose file opens, or nothing when no generation says so.
    pub claims: Option<Vec<String>>,
    /// The ports it may bind, or nothing when it may bind any.
    pub binds: Option<Vec<String>>,
}

pub fn ps(json: bool) -> Result<()> {
    let rows = rows()?;
    if json {
        println!("{}", render_ps_json(&rows)?);
    } else {
        println!("{}", render_ps_table(&rows));
    }
    Ok(())
}

fn rows() -> Result<Vec<PsRow>> {
    let mut rows = Vec::new();
    let mut errors = Vec::new();
    for (manager, user) in [("system", false), ("user", true)] {
        match list_units(user) {
            Ok(units) => {
                let names = units.iter().map(|unit| unit.unit.as_str());
                let mut details =
                    details(user, &names.collect::<Vec<_>>()).unwrap_or_else(|error| {
                        errors.push(format!("{manager}: {error:#}"));
                        BTreeMap::new()
                    });
                for unit in units {
                    let (composite, service) =
                        grouping(user, &unit.unit).unwrap_or_else(|_| ("-".into(), "-".into()));
                    let detail = details.remove(&unit.unit).unwrap_or_default();
                    let result = detail
                        .get("Result")
                        .map_or("-", |result| crate::result_label(result))
                        .to_owned();
                    rows.push(PsRow {
                        manager: manager.into(),
                        composite,
                        service,
                        unit: unit.unit,
                        state: format!("{}/{}", unit.active, unit.sub),
                        result,
                        description: unit.description,
                        item: item(&detail),
                        since: detail.get("StateChangeTimestamp").and_then(|at| utc(at)),
                        restarts: detail.get("NRestarts").and_then(|count| count.parse().ok()),
                        claims: claims(&detail),
                        binds: binds(&detail),
                    });
                }
            }
            Err(error) => errors.push(format!("{manager}: {error:#}")),
        }
    }
    for row in &mut rows {
        if row.manager != "system" {
            continue;
        }
        let Some((_, instance)) = row
            .unit
            .strip_suffix(".service")
            .and_then(|unit| unit.rsplit_once('@'))
        else {
            continue;
        };
        match crate::instances::role(&row.composite, &row.service, instance) {
            Ok(Some((role, warning))) => {
                if let Some(description) = row.description.strip_suffix(')') {
                    row.description = format!("{description}, {role})");
                }
                if let Some(warning) = warning {
                    eprintln!("warning: {warning}");
                }
            }
            Ok(None) => {}
            Err(error) => eprintln!("warning: {}: {error:#}", row.unit),
        }
    }
    if rows.is_empty() && !errors.is_empty() {
        bail!("could not query systemd managers: {}", errors.join("; "));
    }
    for error in errors {
        eprintln!("warning: could not list {error}");
    }
    rows.sort_by(|left, right| {
        left.manager
            .cmp(&right.manager)
            .then_with(|| left.composite.cmp(&right.composite))
            .then_with(|| left.service.cmp(&right.service))
            .then_with(|| left.unit.cmp(&right.unit))
    });
    Ok(rows)
}

/// The properties of every unit, from one call; the values of a repeated one joined by a space.
fn details(user: bool, units: &[&str]) -> Result<BTreeMap<String, BTreeMap<String, String>>> {
    if units.is_empty() {
        return Ok(BTreeMap::new());
    }
    let mut command = Command::new("systemctl");
    if user {
        command.arg("--user");
    }
    let output = command
        .args([
            "show",
            "--timestamp=utc",
            "--property=Id,Result,StateChangeTimestamp,NRestarts,FragmentPath,LogExtraFields,SocketBindAllow,SocketBindDeny",
            "--",
        ])
        .args(units)
        .output()
        .context("querying the properties of the cix units")?;
    if !output.status.success() {
        bail!("{}", command_error(&output));
    }
    Ok(parse_details(&String::from_utf8_lossy(&output.stdout)))
}

fn parse_details(text: &str) -> BTreeMap<String, BTreeMap<String, String>> {
    text.split("\n\n")
        .filter_map(|block| {
            let mut properties = BTreeMap::<String, String>::new();
            for (key, value) in block.lines().filter_map(|line| line.split_once('=')) {
                properties
                    .entry(key.into())
                    .and_modify(|values| {
                        values.push(' ');
                        values.push_str(value);
                    })
                    .or_insert_with(|| value.into());
            }
            Some((properties.remove("Id")?, properties))
        })
        .collect()
}

fn item(detail: &BTreeMap<String, String>) -> Option<String> {
    log_field(detail.get("LogExtraFields")?, "CIX_ITEM")
}

/// `Fri 2027-01-01 20:43:24 UTC` as `2027-01-01T20:43:24Z`.
fn utc(timestamp: &str) -> Option<String> {
    let fields = timestamp.split_whitespace().collect::<Vec<_>>();
    let [_, date, time, "UTC"] = fields[..] else {
        return None;
    };
    Some(format!("{date}T{time}Z"))
}

/// systemd prints `tcp:80` as `tcp80`.
fn binds(detail: &BTreeMap<String, String>) -> Option<Vec<String>> {
    if detail.get("SocketBindDeny")? != "any" {
        return None;
    }
    let allowed = detail.get("SocketBindAllow").map_or("", String::as_str);
    let mut binds = allowed
        .split_whitespace()
        .map(|rule| {
            ["tcp", "udp"]
                .iter()
                .find_map(|protocol| Some(format!("{protocol}:{}", rule.strip_prefix(protocol)?)))
                .unwrap_or_else(|| rule.to_owned())
        })
        .collect::<Vec<_>>();
    binds.sort();
    Some(binds)
}

/// The unit is a link into the generation that made it, also while another one is active.
fn claims(detail: &BTreeMap<String, String>) -> Option<Vec<String>> {
    let service = log_field(detail.get("LogExtraFields")?, "CIX_SERVICE")?;
    let unit = std::fs::read_link(Path::new(detail.get("FragmentPath")?)).ok()?;
    let manifest = crate::activation::load_manifest(unit.parent()?.parent()?).ok()?;
    manifest.services.get(&service)?.claims.clone()
}

fn log_field(fields: &str, name: &str) -> Option<String> {
    fields
        .split_whitespace()
        .find_map(|entry| entry.strip_prefix(name)?.strip_prefix('='))
        .map(str::to_owned)
}

pub fn render_ps_json(rows: &[PsRow]) -> Result<String> {
    serde_json::to_string_pretty(rows).context("serializing cix ps JSON")
}

pub fn render_ps_table(rows: &[PsRow]) -> String {
    let manager_width = width(rows, 7, |row| row.manager.len());
    let composite_width = width(rows, 9, |row| row.composite.len());
    let service_width = width(rows, 7, |row| row.service.len());
    let unit_width = width(rows, 4, |row| row.unit.len());
    let result_width = width(rows, 6, |row| row.result.len());
    let mut table = format!(
        "{:<manager_width$}  {:<composite_width$}  {:<service_width$}  {:<unit_width$}  {:<10}  {:<result_width$}  DESCRIPTION",
        "MANAGER", "COMPOSITE", "SERVICE", "UNIT", "STATE", "RESULT"
    );
    for row in rows {
        write!(
            table,
            "\n{:<manager_width$}  {:<composite_width$}  {:<service_width$}  {:<unit_width$}  {:<10}  {:<result_width$}  {}",
            row.manager,
            row.composite,
            row.service,
            row.unit,
            row.state,
            row.result,
            row.description,
        )
        .expect("writing cix ps table row");
    }
    table
}

fn width(rows: &[PsRow], minimum: usize, value: impl Fn(&PsRow) -> usize) -> usize {
    rows.iter().map(value).max().unwrap_or(minimum).max(minimum)
}

fn grouping(user: bool, unit: &str) -> Result<(String, String)> {
    if unit.ends_with(".slice") {
        return Ok((
            unit.strip_prefix("cix-")
                .and_then(|value| value.strip_suffix(".slice"))
                .unwrap_or("-")
                .to_owned(),
            "-".into(),
        ));
    }
    if unit.ends_with(".target") {
        return Ok((
            unit.strip_prefix("cix-")
                .and_then(|value| value.strip_suffix(".target"))
                .unwrap_or("-")
                .to_owned(),
            "-".into(),
        ));
    }
    let service_unit = if unit.ends_with(".socket") {
        systemctl_value(user, unit, "Service")?
    } else {
        unit.to_owned()
    };
    if !service_unit.ends_with(".service") {
        return Ok(("-".into(), "-".into()));
    }
    if let Ok(fields) = systemctl_value(user, &service_unit, "LogExtraFields") {
        if let (Some(composite), Some(service)) = (
            log_field(&fields, "CIX_COMPOSITE"),
            log_field(&fields, "CIX_SERVICE"),
        ) {
            return Ok((composite, service));
        }
    }
    let slice = systemctl_value(user, &service_unit, "Slice")?;
    let Some(composite) = slice
        .strip_prefix("cix-")
        .and_then(|value| value.strip_suffix(".slice"))
    else {
        return Ok(("-".into(), service_label("-", &service_unit)));
    };
    if composite == "run" {
        return Ok(("-".into(), run_service_label(&service_unit)));
    }
    Ok((
        composite.to_owned(),
        service_label(composite, &service_unit),
    ))
}

fn service_label(composite: &str, unit: &str) -> String {
    let value = unit
        .strip_prefix(&format!("cix-{composite}-"))
        .and_then(|value| value.strip_suffix(".service"))
        .unwrap_or(unit);
    value
        .strip_prefix("edge-")
        .map(|edge| format!("edge/{edge}"))
        .unwrap_or_else(|| value.to_owned())
}

fn run_service_label(unit: &str) -> String {
    let label = service_label("run", unit);
    label
        .rsplit_once('-')
        .filter(|(_, nonce)| {
            nonce.len() == 24 && nonce.bytes().all(|byte| byte.is_ascii_hexdigit())
        })
        .map(|(service, _)| service.to_owned())
        .unwrap_or(label)
}

fn systemctl_value(user: bool, unit: &str, property: &str) -> Result<String> {
    let mut command = Command::new("systemctl");
    if user {
        command.arg("--user");
    }
    let output = command
        .args(["show", unit, "--property", property, "--value"])
        .output()
        .with_context(|| format!("querying {unit} property {property}"))?;
    if !output.status.success() {
        bail!("{}", command_error(&output));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

fn list_units(user: bool) -> Result<Vec<ListedUnit>> {
    let mut command = Command::new("systemctl");
    if user {
        command.arg("--user");
    }
    let output = command
        .args([
            "list-units",
            "cix-*",
            "--all",
            "--output=json",
            "--no-pager",
            "--no-legend",
        ])
        .output()
        .context("invoking systemctl list-units")?;
    if !output.status.success() {
        bail!("{}", command_error(&output));
    }
    serde_json::from_slice(&output.stdout).context("systemctl emitted invalid JSON")
}

fn command_error(output: &Output) -> String {
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stdout = String::from_utf8_lossy(&output.stdout);
    if stderr.trim().is_empty() {
        stdout.trim().to_owned()
    } else {
        stderr.trim().to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn details_come_from_one_call_and_the_unit_text() {
        let text = "Id=cix-a-web.service\nResult=success\nStateChangeTimestamp=Fri 2027-01-01 20:43:24 UTC\nNRestarts=2\nSocketBindAllow=udp53\nSocketBindAllow=tcp8080\nSocketBindDeny=any\nLogExtraFields=CIX_COMPOSITE=a CIX_SERVICE=web CIX_ITEM=/nix/store/x-web\n\nId=cix-a.slice\nStateChangeTimestamp=\n";
        let mut units = parse_details(text);
        let web = units.remove("cix-a-web.service").unwrap();
        assert_eq!(binds(&web).unwrap(), ["tcp:8080", "udp:53"]);
        assert_eq!(item(&web).unwrap(), "/nix/store/x-web");
        assert_eq!(
            utc(&web["StateChangeTimestamp"]).unwrap(),
            "2027-01-01T20:43:24Z"
        );
        let slice = units.remove("cix-a.slice").unwrap();
        assert_eq!(utc(&slice["StateChangeTimestamp"]), None);
        assert_eq!(
            (item(&slice), binds(&slice), claims(&slice)),
            (None, None, None)
        );
    }

    #[test]
    fn labels_compose_services_and_edges() {
        assert_eq!(service_label("stack", "cix-stack-web.service"), "web");
        assert_eq!(
            service_label("stack", "cix-stack-edge-database.service"),
            "edge/database"
        );
        assert_eq!(
            run_service_label("cix-run-tour-app-0123456789abcdeffedcba98.service"),
            "tour-app"
        );
    }

    #[test]
    fn json_output_is_a_stable_golden_view_of_table_rows() {
        let rows = vec![PsRow {
            manager: "user".into(),
            composite: "stack".into(),
            service: "web".into(),
            unit: "cix-stack-web.service".into(),
            state: "active/running".into(),
            result: "success".into(),
            description: "stack/web".into(),
            item: Some("/nix/store/x-web".into()),
            since: Some("2027-01-01T20:43:24Z".into()),
            restarts: Some(0),
            claims: Some(vec!["egress".into()]),
            binds: None,
        }];
        assert_eq!(
            render_ps_json(&rows).unwrap(),
            r#"[
  {
    "manager": "user",
    "composite": "stack",
    "service": "web",
    "unit": "cix-stack-web.service",
    "state": "active/running",
    "result": "success",
    "description": "stack/web",
    "item": "/nix/store/x-web",
    "since": "2027-01-01T20:43:24Z",
    "restarts": 0,
    "claims": [
      "egress"
    ],
    "binds": null
  }
]"#
        );
        assert_eq!(
            render_ps_table(&rows),
            "MANAGER  COMPOSITE  SERVICE  UNIT                   STATE       RESULT   DESCRIPTION\nuser     stack      web      cix-stack-web.service  active/running  success  stack/web"
        );
    }
}
