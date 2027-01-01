//! Neutral alpha manifest schema, validation, and canonical serialization.
//! Intentional module-map omission: single-module crate (the D67 stratum-1a manifest contract is owned whole).

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Component, Path, PathBuf};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use url::Url;

#[derive(Debug, Clone)]
pub struct Spec<T = String> {
    pub cix_manifest: u32,
    pub kind: ManifestKind,
    pub build_args: BTreeMap<String, String>,
    pub services: BTreeMap<String, Service<T>>,
}

#[derive(Debug, Clone, Copy, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ManifestKind {
    #[default]
    Service,
    App,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Service<T = String> {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub start: Vec<T>,
    /// Read-only sparse-rootfs paths projected from the store item in system mode.
    pub mounts: Option<Vec<PathBuf>>,
    /// Pre-start argv run in the service sandbox on every start.
    ///
    /// It follows the same output-relative executable and environment interpolation rules as
    /// `start` and must be idempotent.
    pub start_pre: Option<Vec<T>>,
    #[serde(default)]
    pub env: BTreeMap<String, Env<T>>,
    #[serde(default)]
    pub secrets: BTreeMap<String, Secret>,
    #[serde(default)]
    pub ports: BTreeMap<String, Port>,
    /// Named systemd socket-activation file descriptors accepted by this service.
    #[serde(default)]
    pub listeners: BTreeMap<String, Listener>,
    #[serde(default)]
    pub dirs: Dirs,
    pub readiness: Option<Readiness>,
    pub liveness: Option<Liveness>,
    pub network: Option<Network>,
    // `grants` is reserved for the future compose-side loosening field.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub claims: Vec<Claim>,
    pub shm: Option<String>,
    #[serde(rename = "stopSignal")]
    pub stop_signal: Option<String>,
    pub jit: Option<bool>,
    #[serde(default)]
    pub egress: bool,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(untagged)]
pub enum Claim {
    Named(String),
    Device(DeviceClaim),
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct DeviceClaim {
    pub device: PathBuf,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Env<T = String> {
    #[serde(rename = "type")]
    pub legacy_type: Option<String>,
    pub default: Option<T>,
    #[serde(default)]
    pub required: bool,
    #[serde(default)]
    pub secret: bool,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Secret {
    #[serde(rename = "as")]
    pub as_env: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Port {
    pub env: Option<String>,
    pub value: Option<u16>,
    pub protocol: Protocol,
}

/// A named inherited listener.
///
/// Manifest v3 deliberately supports only TCP stream listeners. The listener name is passed to the
/// service through systemd's `LISTEN_FDNAMES` protocol.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Listener {
    #[serde(rename = "type")]
    pub listener_type: String,
}

#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Protocol {
    Tcp,
    Udp,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Dirs {
    #[serde(default)]
    pub state: Vec<PathBuf>,
    #[serde(default)]
    pub cache: Vec<PathBuf>,
    #[serde(default)]
    pub logs: Vec<PathBuf>,
    #[serde(default)]
    pub config: Vec<PathBuf>,
    pub run: Option<Vec<PathBuf>>,
    #[serde(default)]
    pub data: Vec<DataDir>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct DataDir {
    pub path: PathBuf,
    #[serde(default)]
    pub ro: bool,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Readiness {
    #[serde(flatten)]
    pub probe: Probe,
    pub timeout: String,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Liveness {
    #[serde(flatten)]
    pub probe: Probe,
    pub interval: String,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Probe {
    #[serde(rename = "type")]
    pub probe_type: ProbeType,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
}

#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ProbeType {
    Http,
    Tcp,
    Notify,
}

#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Network {
    Host,
}

impl Spec {
    pub fn from_slice(json: &[u8]) -> Result<Self> {
        let value: serde_json::Value =
            serde_json::from_slice(json).context("failed to parse cix-manifest.json")?;
        let version = value
            .get("cixManifest")
            .and_then(serde_json::Value::as_u64)
            .context("cix-manifest.json field \"cixManifest\" must be an integer")?;
        let version = u32::try_from(version).context("cixManifest version is too large")?;
        if version != 0 {
            bail!("unsupported cixManifest version {version}; rebuild with the current cix")
        }
        let mut body = value
            .as_object()
            .cloned()
            .context("cix-manifest.json must be a JSON object")?;
        body.remove("cixManifest");
        let build_args = body
            .remove("buildArgs")
            .map(serde_json::from_value)
            .transpose()
            .context("cix-manifest.json field \"buildArgs\" must map ARG names to values")?
            .unwrap_or_default();
        if body.contains_key("health") {
            bail!(
                "manifest field \"health\" is obsolete; replace it with typed \"readiness\" and/or \"liveness\" probes (http, tcp, or notify)"
            );
        }
        let kind = body
            .remove("kind")
            .map(serde_json::from_value)
            .transpose()
            .context("cix-manifest.json field \"kind\" must be service or app")?
            .unwrap_or_default();
        let service: Service = serde_json::from_value(serde_json::Value::Object(body))
            .context("failed to parse cix-manifest.json def-node")?;
        let spec = Self {
            cix_manifest: 0,
            kind,
            build_args,
            services: BTreeMap::from([("artifact".to_owned(), service)]),
        };
        spec.validate()?;
        Ok(spec)
    }

    pub fn load(output: &Path) -> Result<Self> {
        let path = output.join("cix-manifest.json");
        if !path.exists() {
            bail!(
                "{} has no cix-manifest.json: it is a manifest-less ITEM (D68); items are build products, so use SERVICE/APP to declare a runnable contract",
                output.display()
            );
        }
        let json = fs::read(&path)
            .with_context(|| format!("failed to read manifest at {}", path.display()))?;
        let mut spec = Self::from_slice(&json)?;
        if let Some(name) = item_name_from_store_path(output) {
            let service = spec
                .services
                .remove("artifact")
                .expect("parsed bare def-node");
            spec.services.insert(name, service);
        }
        Ok(spec)
    }

    pub fn select_service<'a>(&'a self, requested: Option<&str>) -> Result<(&'a str, &'a Service)> {
        if requested.is_some() {
            bail!("a version-0 manifest is one def-node and has no #service selector")
        }
        let (name, service) = self.services.first_key_value().unwrap();
        Ok((name, service))
    }

    fn validate(&self) -> Result<()> {
        if self.cix_manifest != 0 {
            bail!(
                "unsupported cixManifest version {}; rebuild with the current cix",
                self.cix_manifest
            );
        }
        if self.services.is_empty() {
            bail!("cix-manifest.json must declare at least one service");
        }

        for (name, service) in &self.services {
            validate_name("service", name)?;
            service
                .validate(self.kind)
                .with_context(|| format!("invalid service {name:?}"))?;
        }
        Ok(())
    }

    pub fn to_canonical_json(&self) -> Result<String> {
        let service = self
            .services
            .first_key_value()
            .map(|(_, service)| service)
            .context("bare manifest has no def-node")?;
        let mut value = canonical_service(service)?;
        value.insert("cixManifest".to_owned(), Value::from(0));
        if !self.build_args.is_empty() {
            value.insert(
                "buildArgs".to_owned(),
                serde_json::to_value(&self.build_args)?,
            );
        }
        if self.kind != ManifestKind::Service {
            value.insert("kind".to_owned(), serde_json::to_value(self.kind)?);
        }
        let mut json = serde_json::to_string_pretty(&Value::Object(value))?;
        json.push('\n');
        Ok(json)
    }
}

fn canonical_service(service: &Service) -> Result<Map<String, Value>> {
    let mut value = Map::new();
    value.insert("start".into(), serde_json::to_value(&service.start)?);
    if let Some(mounts) = &service.mounts {
        if !mounts.is_empty() {
            value.insert("mounts".into(), serde_json::to_value(mounts)?);
        }
    }
    if let Some(start_pre) = &service.start_pre {
        value.insert("start_pre".into(), serde_json::to_value(start_pre)?);
    }
    value.insert("env".into(), canonical_env(&service.env)?);
    if !service.ports.is_empty() {
        value.insert("ports".into(), canonical_ports(&service.ports));
    }
    if !service.listeners.is_empty() {
        value.insert(
            "listeners".into(),
            serde_json::to_value(&service.listeners)?,
        );
    }
    if let Some(readiness) = &service.readiness {
        value.insert("readiness".into(), serde_json::to_value(readiness)?);
    }
    if let Some(liveness) = &service.liveness {
        value.insert("liveness".into(), serde_json::to_value(liveness)?);
    }
    if !service.secrets.is_empty() {
        value.insert("secrets".into(), canonical_secrets(&service.secrets));
    }
    if let Some(dirs) = canonical_dirs(&service.dirs)? {
        value.insert("dirs".into(), dirs);
    }
    if !service.claims.is_empty() {
        value.insert("claims".into(), serde_json::to_value(&service.claims)?);
    }
    if let Some(shm) = &service.shm {
        value.insert("shm".into(), Value::String(shm.clone()));
    }
    if let Some(stop_signal) = &service.stop_signal {
        value.insert("stopSignal".into(), Value::String(stop_signal.clone()));
    }
    if let Some(jit) = service.jit {
        value.insert("jit".into(), Value::Bool(jit));
    }
    if service.egress {
        value.insert("egress".into(), Value::Bool(true));
    }
    if let Some(network) = service.network {
        value.insert("network".into(), serde_json::to_value(network)?);
    }
    Ok(value)
}

fn canonical_env(env: &BTreeMap<String, Env>) -> Result<Value> {
    let mut values = Map::new();
    for (name, declaration) in env {
        let mut fields = Map::new();
        if let Some(default) = &declaration.default {
            fields.insert("default".into(), Value::String(default.clone()));
        }
        if declaration.required {
            fields.insert("required".into(), Value::Bool(true));
        }
        if declaration.secret {
            fields.insert("secret".into(), Value::Bool(true));
        }
        values.insert(name.clone(), Value::Object(fields));
    }
    Ok(Value::Object(values))
}

fn canonical_ports(ports: &BTreeMap<String, Port>) -> Value {
    let mut values = Map::new();
    for (name, port) in ports {
        let mut fields = Map::new();
        if let Some(env) = &port.env {
            fields.insert("env".into(), Value::String(env.clone()));
        }
        if let Some(port) = port.value {
            fields.insert("value".into(), Value::from(port));
        }
        fields.insert(
            "protocol".into(),
            Value::String(
                match port.protocol {
                    Protocol::Tcp => "tcp",
                    Protocol::Udp => "udp",
                }
                .into(),
            ),
        );
        values.insert(name.clone(), Value::Object(fields));
    }
    Value::Object(values)
}

fn canonical_secrets(secrets: &BTreeMap<String, Secret>) -> Value {
    let mut values = Map::new();
    for (name, secret) in secrets {
        let mut fields = Map::new();
        if let Some(as_env) = &secret.as_env {
            fields.insert("as".into(), Value::String(as_env.clone()));
        }
        values.insert(name.clone(), Value::Object(fields));
    }
    Value::Object(values)
}

fn canonical_dirs(dirs: &Dirs) -> Result<Option<Value>> {
    let mut value = Map::new();
    for (role, paths) in [
        ("state", dirs.state.as_slice()),
        ("cache", dirs.cache.as_slice()),
        ("logs", dirs.logs.as_slice()),
        ("config", dirs.config.as_slice()),
        ("run", dirs.run.as_deref().unwrap_or_default()),
    ] {
        if !paths.is_empty() {
            value.insert(role.into(), serde_json::to_value(paths)?);
        }
    }
    if !dirs.data.is_empty() {
        value.insert("data".into(), serde_json::to_value(&dirs.data)?);
    }
    Ok((!value.is_empty()).then_some(Value::Object(value)))
}

fn item_name_from_store_path(output: &Path) -> Option<String> {
    let name = output.file_name()?.to_str()?;
    let (_, name) = name.split_once('-')?;
    let name = name.strip_prefix("cix-item-").unwrap_or(name);
    validate_name("item", name).ok()?;
    Some(name.to_owned())
}

impl Service {
    fn validate(&self, kind: ManifestKind) -> Result<()> {
        validate_command("start", &self.start, &self.env)?;
        if let Some(start_pre) = &self.start_pre {
            validate_command("start_pre", start_pre, &self.env)?;
        }
        if let Some(readiness) = &self.readiness {
            readiness
                .probe
                .validate()
                .context("readiness probe is invalid")?;
            parse_duration(&readiness.timeout).context("readiness.timeout is invalid")?;
        }
        if let Some(liveness) = &self.liveness {
            liveness
                .probe
                .validate()
                .context("liveness probe is invalid")?;
            parse_duration(&liveness.interval).context("liveness.interval is invalid")?;
        }

        for name in self.env.keys() {
            validate_env_name(name)?;
        }
        for (name, secret) in &self.secrets {
            validate_name("secret", name)?;
            if let Some(as_env) = &secret.as_env {
                validate_env_name(as_env)?;
                if !as_env.ends_with("_FILE") {
                    bail!("secret {name:?} AS variable {as_env:?} must end in _FILE; it carries a credential path, never a secret value");
                }
                if self.env.contains_key(as_env) {
                    bail!("secret {name:?} AS variable {as_env:?} conflicts with declared env");
                }
            }
        }

        for (name, port) in &self.ports {
            validate_name("port", name)?;
            match (&port.env, port.value) {
                (Some(env_name), None) => {
                    let env = self.env.get(env_name).with_context(|| {
                        format!(
                            "port {name:?} refers to undeclared environment variable {env_name:?}"
                        )
                    })?;
                    if let Some(default) = &env.default {
                        parse_port(default).with_context(|| {
                            format!(
                                "default for ports-referenced environment variable {env_name:?} must be a port"
                            )
                        })?;
                    }
                }
                (None, Some(0)) => bail!("port {name:?} value must be between 1 and 65535"),
                (None, Some(_)) => {}
                (Some(_), Some(_)) => {
                    bail!("port {name:?} must declare exactly one of \"env\" or \"value\"")
                }
                (None, None) => {
                    bail!("port {name:?} must declare exactly one of \"env\" or \"value\"")
                }
            }
        }

        for (name, listener) in &self.listeners {
            validate_name("listener", name)?;
            if self.ports.contains_key(name) {
                bail!("listener {name:?} conflicts with a port of the same name");
            }
            if listener.listener_type != "stream" {
                bail!(
                    "listener {name:?} type {:?} is not yet supported; only \"stream\" is supported",
                    listener.listener_type
                );
            }
        }

        let mut seen: BTreeSet<&Path> = BTreeSet::new();
        for (role, paths) in self.dirs.roles() {
            for path in paths {
                validate_app_path(role, path)?;
                if !seen.insert(path) {
                    bail!(
                        "directory path {} is declared more than once",
                        path.display()
                    );
                }
            }
        }
        for data in &self.dirs.data {
            validate_absolute_clean_path(&data.path, "DIR path")?;
            if !seen.insert(&data.path) {
                bail!(
                    "directory path {} is declared more than once",
                    data.path.display()
                );
            }
        }
        validate_mounts(self.mounts.as_deref().unwrap_or_default())?;
        self.validate_capabilities()?;
        self.validate_kind(kind)?;
        Ok(())
    }

    fn validate_kind(&self, kind: ManifestKind) -> Result<()> {
        match kind {
            ManifestKind::Service => Ok(()),
            ManifestKind::App => {
                if self.start_pre.is_some() {
                    bail!("kind app must not declare start_pre (D47)");
                }
                if !self.ports.is_empty() {
                    bail!("kind app must not declare ports (D47)");
                }
                if !self.listeners.is_empty() {
                    bail!("kind app must not declare listeners (D47)");
                }
                if !self.dirs.logs.is_empty()
                    || !self.dirs.config.is_empty()
                    || !self.dirs.data.is_empty()
                    || self
                        .dirs
                        .run
                        .as_ref()
                        .is_some_and(|paths| !paths.is_empty())
                {
                    bail!("kind app permits only state and cache directories (D47)");
                }
                Ok(())
            }
        }
    }

    pub fn has_network(&self) -> bool {
        !self.ports.is_empty() || self.network == Some(Network::Host)
    }

    pub fn has_claim(&self, claim: &str) -> bool {
        self.claims
            .iter()
            .any(|declared| matches!(declared, Claim::Named(name) if name == claim))
            || (claim == "jit" && self.jit == Some(true))
            || (claim == "egress" && self.egress)
    }

    pub fn device_claims(&self) -> impl Iterator<Item = &Path> {
        self.claims.iter().filter_map(|claim| match claim {
            Claim::Device(device) => Some(device.device.as_path()),
            Claim::Named(_) => None,
        })
    }

    pub fn has_device_claim(&self) -> bool {
        self.has_claim("gpu") || self.device_claims().next().is_some()
    }

    fn validate_capabilities(&self) -> Result<()> {
        if self.jit.is_some() || self.egress || self.network.is_some() {
            bail!("legacy capability fields are not supported; use the \"claims\" list")
        }
        let mut seen = BTreeSet::new();
        for claim in &self.claims {
            let key = match claim {
                Claim::Named(name) => {
                    if !matches!(name.as_str(), "jit" | "egress" | "loopback" | "gpu") {
                        bail!("unknown claim {name:?}; supported claims: jit, egress, loopback, gpu, device");
                    }
                    name.clone()
                }
                Claim::Device(device) => {
                    validate_device_path(&device.device)?;
                    format!("device:{}", device.device.display())
                }
            };
            if !seen.insert(key) {
                bail!("claim {claim:?} is declared more than once");
            }
        }
        if let Some(shm) = &self.shm {
            parse_size_bytes(shm)?;
        }
        Ok(())
    }
}

impl Probe {
    fn validate(&self) -> Result<()> {
        match (self.probe_type, self.target.as_deref()) {
            (ProbeType::Notify, None) => Ok(()),
            (ProbeType::Notify, Some(_)) => bail!("notify probes must not declare target"),
            (ProbeType::Http, Some(target)) => validate_http_target(target),
            (ProbeType::Tcp, Some(target)) => validate_tcp_target(target),
            (ProbeType::Http | ProbeType::Tcp, None) => {
                bail!("http and tcp probes must declare target")
            }
        }
    }
}

pub fn parse_duration(value: &str) -> Result<std::time::Duration> {
    let digits = value.bytes().take_while(u8::is_ascii_digit).count();
    let amount = value
        .get(..digits)
        .filter(|amount| !amount.is_empty())
        .context("duration must start with a positive integer")?
        .parse::<u64>()
        .context("duration is too large")?;
    if amount == 0 {
        bail!("duration must be greater than zero");
    }
    let unit = value.get(digits..).unwrap_or_default();
    let milliseconds = match unit {
        "ms" => Some(amount),
        "s" => amount.checked_mul(1_000),
        "m" | "min" => amount.checked_mul(60_000),
        "h" => amount.checked_mul(3_600_000),
        "d" => amount.checked_mul(86_400_000),
        _ => bail!("duration must use ms, s, min, m, h, or d, for example 500ms or 10s"),
    }
    .context("duration is too large")?;
    Ok(std::time::Duration::from_millis(milliseconds))
}

pub fn format_duration(value: std::time::Duration) -> String {
    if value.subsec_millis() == 0 {
        format!("{}s", value.as_secs())
    } else {
        format!("{}ms", value.as_millis())
    }
}

fn validate_http_target(target: &str) -> Result<()> {
    validate_probe_url(target, "http").map(|_| ())
}

fn validate_tcp_target(target: &str) -> Result<()> {
    let url = validate_probe_url(target, "tcp")?;
    if url.port().is_none() || !url.path().is_empty() || url.query().is_some() {
        bail!("tcp target must be tcp://host:port without a path")
    }
    Ok(())
}

fn validate_probe_url(target: &str, scheme: &str) -> Result<Url> {
    let url = Url::parse(target)
        .with_context(|| format!("{scheme} target must be an absolute {scheme}:// URL"))?;
    if url.scheme() != scheme || url.host().is_none() || url.port() == Some(0) {
        bail!("{scheme} target must be an absolute {scheme}:// URL")
    }
    if !url.username().is_empty() || url.password().is_some() || url.fragment().is_some() {
        bail!("{scheme} target must name only a host, optional port, path, and HTTP query")
    }
    Ok(url)
}

fn validate_device_path(path: &Path) -> Result<()> {
    if !path.is_absolute() || path == Path::new("/dev") || !path.starts_with("/dev") {
        bail!(
            "device claim {} must be an absolute path under /dev",
            path.display()
        );
    }
    if path
        .components()
        .any(|component| matches!(component, Component::ParentDir | Component::CurDir))
    {
        bail!(
            "device claim {} must not contain '.' or '..' components",
            path.display()
        );
    }
    Ok(())
}

/// Bytes of a size such as `64M`, `1G` or `512MiB`; units are binary, in either case, with an
/// optional `B` or `iB`. Zero is refused: a tmpfs of size 0 has no limit at all.
pub fn parse_size_bytes(size: &str) -> Result<u64> {
    let digits = size.bytes().take_while(u8::is_ascii_digit).count();
    let amount = size[..digits].parse::<u64>().ok();
    let suffix = size[digits..].to_ascii_uppercase();
    let unit = suffix
        .strip_suffix("IB")
        .or_else(|| suffix.strip_suffix('B'))
        .unwrap_or(&suffix);
    let scale = match (unit, suffix.as_str()) {
        (_, "" | "B") => Some(0),
        ("K", _) => Some(10),
        ("M", _) => Some(20),
        ("G", _) => Some(30),
        ("T", _) => Some(40),
        ("P", _) => Some(50),
        ("E", _) => Some(60),
        _ => None,
    };
    let (Some(amount), Some(scale)) = (amount, scale) else {
        bail!(
            "size {size:?} must be a number with an optional K, M, G or T, for example 64M or 1G"
        );
    };
    if amount == 0 {
        bail!("size {size:?} is zero; a tmpfs of size 0 has no limit, so give a size such as 64M");
    }
    amount
        .checked_mul(1 << scale)
        .filter(|bytes| bytes >> scale == amount)
        .with_context(|| format!("size {size:?} is too large"))
}

impl Serialize for Spec {
    fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        let service = self
            .services
            .first_key_value()
            .map(|(_, service)| service)
            .ok_or_else(|| serde::ser::Error::custom("bare manifest has no def-node"))?;
        let mut body = serde_json::to_value(service).map_err(serde::ser::Error::custom)?;
        let object = body
            .as_object_mut()
            .ok_or_else(|| serde::ser::Error::custom("bare def-node is not an object"))?;
        object.insert("cixManifest".to_owned(), serde_json::Value::from(0));
        if !self.build_args.is_empty() {
            object.insert(
                "buildArgs".to_owned(),
                serde_json::to_value(&self.build_args).map_err(serde::ser::Error::custom)?,
            );
        }
        if self.kind != ManifestKind::Service {
            object.insert(
                "kind".to_owned(),
                serde_json::to_value(self.kind).map_err(serde::ser::Error::custom)?,
            );
        }
        body.serialize(serializer)
    }
}

fn validate_mounts(mounts: &[PathBuf]) -> Result<()> {
    for (index, mount) in mounts.iter().enumerate() {
        validate_mount_path(mount)?;
        for other in &mounts[..index] {
            if mount.starts_with(other) || other.starts_with(mount) {
                bail!(
                    "mount paths {} and {} overlap; mounts must not be nested",
                    other.display(),
                    mount.display()
                );
            }
        }
    }
    Ok(())
}

fn validate_mount_path(path: &Path) -> Result<()> {
    let value = path.to_str().context("mount path is not valid UTF-8")?;
    validate_unit_path(value, "mount path")?;
    if !path.is_absolute() {
        bail!("mount path {value:?} must be absolute");
    }
    if value == "/" {
        bail!("mount path {value:?} is denied by the D22 v3 filesystem-projection rule");
    }
    if value.ends_with('/') || value.contains("//") {
        bail!("mount path {value:?} must be normalized and must not end in '/'");
    }
    if value
        .split('/')
        .any(|component| matches!(component, "." | ".."))
    {
        bail!("mount path {value:?} must be normalized and contain no '.' or '..' components");
    }
    if denied_mount_path(path) {
        bail!("mount path {value:?} is denied by the D22 v3 filesystem-projection rule");
    }
    Ok(())
}

fn denied_mount_path(path: &Path) -> bool {
    [
        "/nix",
        "/proc",
        "/sys",
        "/dev",
        "/run",
        "/var/lib",
        "/var/cache",
        "/var/log",
        "/etc/passwd",
        "/etc/group",
        "/etc/nsswitch.conf",
        "/etc",
        "/usr",
        "/bin",
    ]
    .iter()
    .any(|denied| path == Path::new(denied))
        || hides_the_system(path)
        || path.parent() == Some(Path::new("/"))
            && path
                .file_name()
                .is_some_and(|name| name.to_string_lossy().starts_with("lib"))
}

impl Env {
    pub fn default_string(&self) -> Option<String> {
        self.default.clone()
    }
}

impl Dirs {
    pub fn roles(&self) -> [(&'static str, &[PathBuf]); 5] {
        [
            ("state", &self.state),
            ("cache", &self.cache),
            ("logs", &self.logs),
            ("config", &self.config),
            ("run", self.run.as_deref().unwrap_or_default()),
        ]
    }
}

pub fn parse_port(value: &str) -> Result<u16> {
    let port = value.parse::<u16>().context("expected a port number")?;
    if port == 0 {
        bail!("port must be between 1 and 65535");
    }
    Ok(port)
}

fn validate_command(
    field: &str,
    command: &[String],
    declarations: &BTreeMap<String, Env>,
) -> Result<()> {
    if command.is_empty() {
        bail!("{field} must contain at least one argument");
    }
    if command.iter().any(|arg| arg.contains(['\0', '\n', '\r'])) {
        bail!("{field} arguments must not contain NUL or newlines");
    }

    for arg in command {
        for variable in referenced_variables(arg)
            .with_context(|| format!("invalid interpolation in {field} argument {arg:?}"))?
        {
            if !declarations.contains_key(&variable) {
                bail!("{field} references undeclared environment variable ${variable}");
            }
        }
    }
    Ok(())
}

pub fn referenced_variables(value: &str) -> Result<BTreeSet<String>> {
    let bytes = value.as_bytes();
    let mut variables = BTreeSet::new();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] != b'$' {
            index += 1;
            continue;
        }
        index += 1;
        if index >= bytes.len() || !is_env_start(bytes[index]) {
            bail!("a '$' must be followed by an environment variable name");
        }
        let start = index;
        index += 1;
        while index < bytes.len() && is_env_continue(bytes[index]) {
            index += 1;
        }
        variables.insert(value[start..index].to_owned());
    }
    Ok(variables)
}

fn validate_name(kind: &str, name: &str) -> Result<()> {
    let mut chars = name.chars();
    if !chars.next().is_some_and(|ch| ch.is_ascii_alphanumeric())
        || !chars.all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '.' | '-'))
    {
        bail!(
            "{kind} name {name:?} must start with an ASCII letter or digit and contain only ASCII letters, digits, '.', '-', or '_'"
        );
    }
    Ok(())
}

fn validate_env_name(name: &str) -> Result<()> {
    let bytes = name.as_bytes();
    if bytes.is_empty()
        || !is_env_start(bytes[0])
        || !bytes[1..].iter().copied().all(is_env_continue)
    {
        bail!("environment variable name {name:?} must match [A-Za-z_][A-Za-z0-9_]*");
    }
    Ok(())
}

fn is_env_start(value: u8) -> bool {
    value.is_ascii_alphabetic() || value == b'_'
}

fn is_env_continue(value: u8) -> bool {
    is_env_start(value) || value.is_ascii_digit()
}

fn validate_app_path(role: &str, path: &Path) -> Result<()> {
    validate_absolute_clean_path(path, &format!("{role} directory"))?;
    Ok(())
}

fn validate_absolute_clean_path(path: &Path, label: &str) -> Result<()> {
    if !path.is_absolute() {
        bail!("{label} {} must be absolute", path.display());
    }
    if path
        .components()
        .any(|component| matches!(component, Component::ParentDir | Component::CurDir))
    {
        bail!(
            "{label} {} must not contain '.' or '..' components",
            path.display()
        );
    }
    let value = path
        .to_str()
        .with_context(|| format!("{label} is not valid UTF-8"))?;
    validate_unit_path(value, label)?;
    if value == "/" || hides_the_system(path) {
        bail!("{label} {value:?} would hide the store or the kernel's own files from the service");
    }
    Ok(())
}

/// Programs that systemd starts for cix as root come from the store.
fn hides_the_system(path: &Path) -> bool {
    ["/nix", "/proc", "/sys", "/dev"]
        .iter()
        .any(|denied| path.starts_with(denied))
}

/// A path goes into systemd settings that hold lists: of words, and of `source:destination`.
fn validate_unit_path(value: &str, label: &str) -> Result<()> {
    if let Some(character) = value.chars().find(|character| {
        character.is_control()
            || character.is_whitespace()
            || matches!(character, '"' | '\'' | '\\' | ':')
    }) {
        bail!("{label} {value:?} must not contain {character:?}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_and_serializes_the_v0_def_node() {
        let spec = Spec::from_slice(
            br#"{"cixManifest":0,"buildArgs":{"FLAVOR":"debug"},"start":["bin/app","$PORT"],"env":{"PORT":{"default":"8080"}},"ports":{"http":{"env":"PORT","protocol":"tcp"}},"listeners":{"admin":{"type":"stream"}},"claims":["jit"]}"#,
        )
        .unwrap();
        let service = spec.select_service(None).unwrap().1;
        assert_eq!(service.start, ["bin/app", "$PORT"]);
        assert!(service.has_claim("jit"));
        let serialized = serde_json::to_value(&spec).unwrap();
        assert_eq!(serialized["cixManifest"], 0);
        assert_eq!(serialized["buildArgs"]["FLAVOR"], "debug");
    }

    #[test]
    fn item_paths_cannot_hide_the_store_or_add_to_a_unit() {
        let spec = |field: &str, path: &str| {
            let path = serde_json::to_string(path).unwrap();
            let body = match field {
                "mounts" => format!(r#""mounts":[{path}]"#),
                "data" => format!(r#""dirs":{{"data":[{{"path":{path}}}]}}"#),
                role => format!(r#""dirs":{{"{role}":[{path}]}}"#),
            };
            Spec::from_slice(
                format!(r#"{{"cixManifest":0,"start":["bin/app"],{body}}}"#).as_bytes(),
            )
        };
        for field in ["mounts", "state", "cache", "run"] {
            assert!(spec(field, "/srv/50%+a_b").is_ok(), "{field}");
            for path in [
                "/nix",
                "/nix/store/x",
                "/proc/self",
                "/dev/x",
                "/",
                "/a b",
                "/a\nUser=root",
                "/a:/b",
                "/a\\b",
                "/a\"b",
            ] {
                assert!(spec(field, path).is_err(), "{field} {path:?}");
            }
        }
    }

    #[test]
    fn rejects_every_nonzero_version_with_the_rebuild_hint() {
        for version in [1, 2, 3, 4, 5, 99] {
            let error = Spec::from_slice(format!(r#"{{"cixManifest":{version}}}"#).as_bytes())
                .unwrap_err()
                .to_string();
            assert_eq!(
                error,
                format!("unsupported cixManifest version {version}; rebuild with the current cix")
            );
        }
    }

    #[test]
    fn validates_current_schema_fields() {
        for json in [
            r#"{"cixManifest":0,"start":["bin/app"],"jit":true}"#,
            r#"{"cixManifest":0,"start":["bin/app"],"grants":["jit"]}"#,
            r#"{"cixManifest":0,"start":["bin/app"],"claims":["all"]}"#,
            r#"{"cixManifest":0,"start":["bin/app"],"listeners":{"dns":{"type":"datagram"}}}"#,
            r#"{"cixManifest":0,"start":["bin/app"],"ports":{"http":{"protocol":"tcp"}}}"#,
            r#"{"cixManifest":0,"services":{}}"#,
        ] {
            assert!(Spec::from_slice(json.as_bytes()).is_err(), "{json}");
        }
    }

    #[test]
    fn health_schema_is_typed_and_refuses_the_v0_exec_shape_with_a_migration() {
        let spec = Spec::from_slice(
            br#"{
                "cixManifest": 0,
                "start": ["bin/app"],
                "readiness": {"type": "http", "target": "http://127.0.0.1:8080/healthz", "timeout": "90s"},
                "liveness": {"type": "tcp", "target": "tcp://127.0.0.1:8080", "interval": "10s"}
            }"#,
        )
        .unwrap();
        let service = spec.select_service(None).unwrap().1;
        assert_eq!(
            service.readiness.as_ref().unwrap().probe.probe_type,
            ProbeType::Http
        );
        assert_eq!(
            service.liveness.as_ref().unwrap().probe.probe_type,
            ProbeType::Tcp
        );

        let error = Spec::from_slice(
            br#"{"cixManifest":0,"start":["bin/app"],"health":{"exec":["bin/check"],"interval":"30s"}}"#,
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("field \"health\" is obsolete"), "{error}");
        assert!(error.contains("readiness"), "{error}");
        assert!(error.contains("liveness"), "{error}");
    }

    #[test]
    fn health_schema_validates_probe_targets_and_durations() {
        for json in [
            r#"{"cixManifest":0,"start":["bin/app"],"readiness":{"type":"notify","target":"tcp://127.0.0.1:8080","timeout":"10s"}}"#,
            r#"{"cixManifest":0,"start":["bin/app"],"readiness":{"type":"http","timeout":"10s"}}"#,
            r#"{"cixManifest":0,"start":["bin/app"],"readiness":{"type":"http","target":"tcp://127.0.0.1:8080","timeout":"10s"}}"#,
            r#"{"cixManifest":0,"start":["bin/app"],"liveness":{"type":"tcp","target":"tcp://127.0.0.1:8080/path","interval":"10s"}}"#,
            r#"{"cixManifest":0,"start":["bin/app"],"liveness":{"type":"tcp","target":"tcp://127.0.0.1:0","interval":"10s"}}"#,
            r#"{"cixManifest":0,"start":["bin/app"],"liveness":{"type":"notify","interval":"0s"}}"#,
            r#"{"cixManifest":0,"start":["bin/app"],"liveness":{"type":"exec","interval":"10s"}}"#,
        ] {
            assert!(Spec::from_slice(json.as_bytes()).is_err(), "{json}");
        }
        assert_eq!(format_duration(parse_duration("500ms").unwrap()), "500ms");
        assert_eq!(format_duration(parse_duration("2min").unwrap()), "120s");
    }

    #[test]
    fn validates_device_claim_forms_and_shm_sizes() {
        let accepted = Spec::from_slice(
            br#"{"cixManifest":0,"start":["bin/app"],"claims":["gpu",{"device":"/dev/video0"}],"shm":"256M"}"#,
        )
        .unwrap();
        let service = accepted.select_service(None).unwrap().1;
        assert!(service.has_claim("gpu"));
        assert_eq!(
            service.device_claims().collect::<Vec<_>>(),
            [Path::new("/dev/video0")]
        );

        for json in [
            r#"{"cixManifest":0,"start":["bin/app"],"claims":[{"device":"ttyUSB0"}]}"#,
            r#"{"cixManifest":0,"start":["bin/app"],"claims":[{"device":"/dev/null","extra":true}]}"#,
            r#"{"cixManifest":0,"start":["bin/app"],"claims":[{"gpu":"/dev/dri"}]}"#,
            r#"{"cixManifest":0,"start":["bin/app"],"claims":["gpu","gpu"]}"#,
            r#"{"cixManifest":0,"start":["bin/app"],"shm":"-1G"}"#,
            r#"{"cixManifest":0,"start":["bin/app"],"shm":"1Z"}"#,
        ] {
            assert!(Spec::from_slice(json.as_bytes()).is_err(), "{json}");
        }
    }

    #[test]
    fn app_constraints_and_manifestless_items_remain_explicit() {
        let error = format!("{:#}", Spec::from_slice(
            br#"{"cixManifest":0,"kind":"app","start":["bin/app"],"ports":{"http":{"value":8080,"protocol":"tcp"}}}"#,
        )
        .unwrap_err());
        assert!(error.contains("app must not declare ports"), "{error}");

        let item = tempfile::tempdir().unwrap();
        let error = Spec::load(item.path()).unwrap_err().to_string();
        assert!(error.contains("manifest-less ITEM (D68)"), "{error}");
    }

    #[test]
    fn directories_allow_arbitrary_clean_paths_and_reject_duplicates() {
        let spec = Spec::from_slice(
            br#"{
                "cixManifest": 0,
                "start": ["bin/app"],
                "dirs": {
                    "state": ["/srv/app/state"],
                    "cache": ["/app/cache"],
                    "logs": ["/app/logs"],
                    "config": ["/config/app"],
                    "run": ["/tmp/app/run"],
                    "data": [{"path": "/media", "ro": true}, {"path": "/consume", "ro": false}]
                }
            }"#,
        )
        .unwrap();
        assert!(spec.select_service(None).unwrap().1.dirs.data[0].ro);

        for json in [
            r#"{"cixManifest":0,"start":["bin/app"],"dirs":{"logs":["relative"]}}"#,
            r#"{"cixManifest":0,"start":["bin/app"],"dirs":{"run":["/tmp/../app"]}}"#,
            r#"{"cixManifest":0,"start":["bin/app"],"dirs":{"state":["/same"],"data":[{"path":"/same","ro":false}]}}"#,
        ] {
            assert!(Spec::from_slice(json.as_bytes()).is_err(), "{json}");
        }
    }

    #[test]
    fn role_directories_may_be_nested_under_artifact_mounts() {
        let spec = Spec::from_slice(
            br#"{
                "cixManifest": 0,
                "start": ["bin/app"],
                "mounts": ["/var/www"],
                "dirs": {
                    "state": ["/var/www/db", "/var/www/images/uploads/logos"]
                }
            }"#,
        )
        .unwrap();
        let service = spec.select_service(None).unwrap().1;
        assert_eq!(service.dirs.state.len(), 2);
    }

    #[test]
    fn sizes_are_binary_in_bytes_and_zero_is_refused() {
        for (size, bytes) in [
            ("64M", 64 << 20),
            ("64m", 64 << 20),
            ("64MiB", 64 << 20),
            ("64MB", 64 << 20),
            ("1G", 1 << 30),
            ("4096", 4096),
            ("4096B", 4096),
        ] {
            assert_eq!(parse_size_bytes(size).unwrap(), bytes, "{size}");
        }
        for (size, teaching) in [
            ("0", "is zero"),
            ("0M", "is zero"),
            ("64X", "optional K, M, G or T"),
            ("M", "optional K, M, G or T"),
            ("64MIBB", "optional K, M, G or T"),
            ("20000000E", "too large"),
        ] {
            let error = parse_size_bytes(size).unwrap_err().to_string();
            assert!(error.contains(teaching), "{size}: {error}");
        }
    }

    #[test]
    fn loopback_is_a_supported_claim() {
        let spec = Spec::from_slice(
            br#"{"cixManifest":0,"start":["bin/app"],"claims":["egress","loopback"]}"#,
        )
        .unwrap();
        assert!(spec.services.values().next().unwrap().has_claim("loopback"));
        let error =
            Spec::from_slice(br#"{"cixManifest":0,"start":["bin/app"],"claims":["localhost"]}"#)
                .unwrap_err();
        assert!(format!("{error:#}").contains("loopback"), "{error:#}");
    }
}
