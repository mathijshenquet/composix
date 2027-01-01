//! Network sandbox projection (D43, amended by CIP-115 §3.4).
//!
//! A service without ports or claims gets no network. Outside a pod, a service
//! with a network uses the host's: it binds only its declared ports and cannot
//! reach cix's pods; `egress` dials out with host loopback closed and DNS from
//! the uplink resolver, and `loopback` opens loopback. A pod member uses the
//! pod's namespace instead. systemd has no setting for the host's other
//! addresses or for abstract unix sockets, so those stay open on the host
//! network.

use std::net::IpAddr;
use std::path::{Path, PathBuf};

use anyhow::{bail, Result};

use crate::config::ResolvedConfig;
use crate::spec::{Protocol, Service};
use crate::unit::UnitCompileOptions;

/// The addresses of cix's pods, which a service on the host network may not reach.
pub const POD_ADDRESS_RANGE: &str = "10.231.0.0/16";

pub(crate) fn add_properties(
    properties: &mut Vec<(String, String)>,
    service: &Service,
    config: &ResolvedConfig,
    options: &UnitCompileOptions,
) -> Result<()> {
    let egress = service.has_claim("egress");
    let loopback = service.has_claim("loopback");
    if let Some(namespace) = &options.network_namespace {
        properties.push((
            "RestrictAddressFamilies".into(),
            "AF_UNIX AF_INET AF_INET6".into(),
        ));
        properties.push((
            "NetworkNamespacePath".into(),
            namespace.display().to_string(),
        ));
        if !egress {
            properties.extend([
                ("IPAddressAllow".into(), "localhost".into()),
                ("IPAddressDeny".into(), "any".into()),
            ]);
        }
        add_socket_bind_restrictions(properties, service, config);
        return Ok(());
    }
    if !(service.has_network() || egress || loopback) {
        properties.push(("RestrictAddressFamilies".into(), "AF_UNIX".into()));
        properties.push(("PrivateNetwork".into(), "yes".into()));
        add_socket_bind_restrictions(properties, service, config);
        return Ok(());
    }
    properties.push((
        "RestrictAddressFamilies".into(),
        "AF_UNIX AF_INET AF_INET6".into(),
    ));
    add_socket_bind_restrictions(properties, service, config);
    if loopback && !egress && !service.has_network() {
        properties.extend([
            ("IPAddressAllow".into(), "localhost".into()),
            ("IPAddressDeny".into(), "any".into()),
        ]);
        return Ok(());
    }
    if egress && !loopback {
        properties.push(("IPAddressDeny".into(), "localhost".into()));
        if let Some(source) = &options.resolver_source {
            require_uplink_nameserver(source)?;
            if options.closed_root.is_none() {
                properties.push((
                    "BindReadOnlyPaths".into(),
                    format!("{}:/etc/resolv.conf", source.display()),
                ));
            }
        }
    }
    properties.push(("IPAddressDeny".into(), POD_ADDRESS_RANGE.into()));
    Ok(())
}

/// The resolv.conf that names the host's uplink resolvers: systemd-resolved's
/// when it runs, otherwise the host's own.
pub fn uplink_resolver_source() -> PathBuf {
    let uplink = PathBuf::from("/run/systemd/resolve/resolv.conf");
    if uplink.is_file() {
        uplink
    } else {
        PathBuf::from("/etc/resolv.conf")
    }
}

fn require_uplink_nameserver(source: &Path) -> Result<()> {
    let nameservers = nameservers(source);
    if nameservers.iter().any(|address| !address.is_loopback()) {
        return Ok(());
    }
    let found = if nameservers.is_empty() {
        "names no nameserver".to_owned()
    } else {
        format!(
            "names only {}, on loopback",
            nameservers
                .iter()
                .map(IpAddr::to_string)
                .collect::<Vec<_>>()
                .join(" ")
        )
    };
    bail!(
        "CLAIM egress closes host loopback, but the host's resolver configuration {} {found}; declare CLAIM loopback in the item or give the service \"loopback\": true in compose to reach it (either opens every service on loopback, since systemd filters addresses, not ports), or give the host a resolver off loopback",
        source.display()
    )
}

fn nameservers(resolv_conf: &Path) -> Vec<IpAddr> {
    let Ok(contents) = std::fs::read_to_string(resolv_conf) else {
        return Vec::new();
    };
    contents
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            (fields.next() == Some("nameserver")).then_some(())?;
            fields.next()?.split('%').next()?.parse::<IpAddr>().ok()
        })
        .collect()
}

fn add_socket_bind_restrictions(
    properties: &mut Vec<(String, String)>,
    service: &Service,
    config: &ResolvedConfig,
) {
    for (name, port) in &service.ports {
        let value = config.ports.get(name).expect("resolved declared port");
        let protocol = match port.protocol {
            Protocol::Tcp => "tcp",
            Protocol::Udp => "udp",
        };
        properties.push(("SocketBindAllow".into(), format!("{protocol}:{value}")));
    }
    properties.push(("SocketBindDeny".into(), "any".into()));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn egress_needs_a_resolver_off_loopback() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("resolv.conf");
        std::fs::write(&path, "# comment\nnameserver 127.0.0.53\nnameserver ::1\n").unwrap();
        let error = require_uplink_nameserver(&path).unwrap_err().to_string();
        assert!(
            error.contains("names only 127.0.0.53 ::1, on loopback"),
            "{error}"
        );
        assert!(error.contains("declare CLAIM loopback"), "{error}");
        std::fs::write(&path, "nameserver 127.0.0.53\nnameserver fe80::1%eth0\n").unwrap();
        require_uplink_nameserver(&path).unwrap();
        let error = require_uplink_nameserver(&directory.path().join("missing"))
            .unwrap_err()
            .to_string();
        assert!(error.contains("names no nameserver"), "{error}");
    }
}
