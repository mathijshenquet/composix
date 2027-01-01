use crate::unit::UnitDegradation;

/// The directive that one line of systemd output calls unknown. The wording differs per systemd version.
pub(crate) fn unknown_directive(line: &str) -> Option<&str> {
    if let Some((_, assignment)) = line.split_once("Unknown assignment: ") {
        return assignment.split_once('=').map(|(name, _)| name);
    }
    ["Unknown lvalue '", "Unknown key name '", "Unknown key '"]
        .into_iter()
        .find_map(|prefix| line.split_once(prefix))
        .and_then(|(_, rest)| rest.split_once('\'').map(|(name, _)| name))
}

pub(crate) fn unknown_assignment_names(diagnostics: &str) -> Vec<String> {
    diagnostics
        .lines()
        .filter_map(unknown_directive)
        .map(str::to_owned)
        .collect()
}

pub(crate) fn warn_degradations(degradations: &[UnitDegradation]) {
    for degradation in degradations {
        match degradation.property.as_str() {
            "PrivatePIDs=yes" => eprintln!(
                "warning: dropped {}: {}; this service shares the host PID namespace (D36 degraded fallback)",
                degradation.property, degradation.reason
            ),
            "PrivateDevices=yes" => {
                eprintln!(
                    "warning: user manager rejected PrivateDevices isolation ({})",
                    degradation.reason
                );
                eprintln!(
                    "warning: retrying without PrivateDevices; this --user service can access the host device namespace (D13 degraded fallback)"
                );
            }
            property => eprintln!("warning: dropped {property}: {}", degradation.reason),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runtime_unknown_assignment_parser_is_directive_specific() {
        assert_eq!(
            unknown_assignment_names("Unknown assignment: PrivatePIDs=yes\n"),
            vec!["PrivatePIDs"]
        );
        // systemd 262
        assert_eq!(
            unknown_assignment_names(
                "/tmp/p.service:4: Unknown key 'PrivatePIDs' in section [Service], ignoring.\n"
            ),
            vec!["PrivatePIDs"]
        );
    }
}
