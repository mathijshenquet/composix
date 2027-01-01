//! Internal daemon (`cix-refusals.service`) that watches binds refused by cgroup
//! BPF programs (normally systemd `SocketBindDeny=`) and writes each refusal to
//! the refusing service's journal so `journalctl -u` and `cix logs` display it.
//!
//! Requirements: Linux 6.7 or newer with BTF (`/sys/kernel/btf/vmlinux`) and
//! `kernel.ftrace_enabled=1`. Tested on `x86_64`; expected to work on
//! `aarch64` (untested). Nothing is pinned in `bpffs`, so all BPF state is
//! released automatically on exit.

use std::{
    collections::HashMap,
    env, fs,
    io::{self, ErrorKind},
    mem::{self, size_of},
    os::fd::{AsRawFd, FromRawFd, OwnedFd},
    os::linux::net::SocketAddrExt,
    os::unix::net::{SocketAddr, UnixDatagram},
    path::{Path, PathBuf},
    ptr,
    time::{Duration, Instant},
};

use anyhow::{bail, ensure, Context, Result};
use aya::{
    maps::{Array, MapData, RingBuf},
    programs::FExit,
    Btf, EbpfLoader, Endianness,
};

const HOOK: &str = "__cgroup_bpf_run_filter_sock_addr";
const FTRACE_SYSCTL: &str = "/proc/sys/kernel/ftrace_enabled";
const DEFAULT_JOURNAL_SOCKET: &str = "/run/systemd/journal/socket";
const EX_UNSUPPORTED: i32 = 78; // EX_CONFIG: matches RestartPreventExitStatus=78
const MAX_RATE_KEYS: usize = 1024;
const MAX_META_ENTRIES: usize = 256;
const META_TTL: Duration = Duration::from_secs(60);
const POLL_TIMEOUT_MS: libc::c_int = 5000;

#[derive(Debug, Clone)]
pub struct RefusalsOptions {
    pub bpf: Option<PathBuf>,
    pub btf: Option<PathBuf>,
    pub window_secs: u64,
}

/// Matches `struct refusal_event` in `crates/cix-run/bpf/refusals.bpf.c`.
#[repr(C)]
#[derive(Clone, Copy)]
struct RefusalEvent {
    pid: u32,
    family: u16,
    protocol: u16,
    port: u16,
    _pad: u16,
    unit: [u8; 256],
}

enum StopReason {
    Signal,
    Unsupported(String),
}

pub fn run(options: RefusalsOptions) -> Result<()> {
    ensure!(
        unsafe { libc::geteuid() } == 0,
        "cix-refusals requires root (uid 0)"
    );
    match run_service(options)? {
        StopReason::Signal => Ok(()),
        StopReason::Unsupported(reason) => {
            eprintln!("cix-refusals: {reason}; staying down");
            std::process::exit(EX_UNSUPPORTED);
        }
    }
}

fn run_service(options: RefusalsOptions) -> Result<StopReason> {
    if let Err(reason) = check_ftrace_enabled(Path::new(FTRACE_SYSCTL)) {
        return Ok(StopReason::Unsupported(reason));
    }
    let bpf_path = resolve_bpf_object(options.bpf)?;
    let btf = match load_btf(options.btf.as_deref()) {
        Ok(btf) => btf,
        Err(reason) => return Ok(StopReason::Unsupported(reason)),
    };
    let mut bpf = match EbpfLoader::new().btf(Some(&btf)).load_file(&bpf_path) {
        Ok(bpf) => bpf,
        Err(err) => {
            return Ok(StopReason::Unsupported(format!(
                "kernel cannot load BPF object against BTF (requires Linux 6.7+ and `{HOOK}`): {err}"
            )));
        }
    };
    let prog: &mut FExit = bpf
        .program_mut("on_sock_addr")
        .context("BPF object is missing `on_sock_addr`")?
        .try_into()?;
    if let Err(err) = prog.load(HOOK, &btf) {
        return Ok(StopReason::Unsupported(format!(
            "kernel has no usable `{HOOK}` symbol (requires Linux 6.7+): {err}"
        )));
    }
    // Release parsed `/sys/kernel/btf/vmlinux` (~27 MiB) back to the OS before entering the daemon loop.
    drop(btf);
    #[cfg(target_env = "gnu")]
    unsafe {
        libc::malloc_trim(0);
    }
    let _link = match prog.attach() {
        Ok(link) => link,
        Err(err) => {
            return Ok(StopReason::Unsupported(format!(
                "attaching fexit to `{HOOK}` failed: {err}"
            )));
        }
    };

    let lost: Array<_, u64> = Array::try_from(bpf.take_map("lost").context("missing `lost` map")?)?;
    let mut ring = RingBuf::try_from(bpf.take_map("events").context("missing `events` map")?)?;
    let signals = SignalGuard::new()?;
    let journal = UnixDatagram::unbound().context("creating journal AF_UNIX socket")?;
    let mut limiter = RateLimiter::new(Duration::from_secs(options.window_secs.max(1)));
    let mut meta_cache = UnitMetaCache::default();
    let mut reported_lost = 0u64;

    notify_ready();
    eprintln!("cix-refusals: watching cgroup BPF bind refusals");

    loop {
        while let Some(item) = ring.next() {
            ensure!(
                item.len() == size_of::<RefusalEvent>(),
                "unexpected refusal event size {}",
                item.len()
            );
            let ev = unsafe { ptr::read_unaligned(item.as_ptr() as *const RefusalEvent) };
            handle_event(&ev, &journal, &mut limiter, &mut meta_cache, Instant::now());
        }
        report_lost(&lost, &mut reported_lost);
        flush_suppressed(
            limiter.drain_expired(Instant::now()),
            &journal,
            &mut meta_cache,
        );

        let mut fds = [
            libc::pollfd {
                fd: signals.fd.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: ring.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        let rc =
            unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, POLL_TIMEOUT_MS) };
        if rc < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == ErrorKind::Interrupted {
                continue;
            }
            return Err(err).context("polling refused-bind ring buffer");
        }
        if fds[0].revents != 0 {
            while let Some(item) = ring.next() {
                if item.len() == size_of::<RefusalEvent>() {
                    let ev = unsafe { ptr::read_unaligned(item.as_ptr() as *const RefusalEvent) };
                    handle_event(&ev, &journal, &mut limiter, &mut meta_cache, Instant::now());
                }
            }
            report_lost(&lost, &mut reported_lost);
            flush_suppressed(limiter.drain_all(), &journal, &mut meta_cache);
            return Ok(StopReason::Signal);
        }
        if let Err(reason) = check_ftrace_enabled(Path::new(FTRACE_SYSCTL)) {
            report_lost(&lost, &mut reported_lost);
            flush_suppressed(limiter.drain_all(), &journal, &mut meta_cache);
            return Ok(StopReason::Unsupported(reason));
        }
    }
}

fn handle_event(
    ev: &RefusalEvent,
    journal: &UnixDatagram,
    limiter: &mut RateLimiter,
    meta_cache: &mut UnitMetaCache,
    now: Instant,
) {
    let unit = decode_unit(&ev.unit);
    let (emit, flushed) = limiter.record(&unit, ev.protocol, ev.port, ev.family, now);
    if let Some(summary) = flushed {
        emit_suppressed(journal, meta_cache, &summary);
    }
    if !emit {
        return;
    }
    let proto = proto_name(ev.protocol);
    let family = family_name(ev.family);
    let msg = format_refusal_message(&unit, proto, ev.port, family, ev.pid);
    if unit.is_empty() {
        eprintln!("cix-refusals: {msg}");
        return;
    }
    let meta = meta_cache.lookup(&unit, now);
    send_journal(
        journal,
        &unit,
        &meta,
        proto,
        family,
        ev.port,
        Some(ev.pid),
        &msg,
    );
}

fn flush_suppressed(
    items: Vec<SuppressedSummary>,
    journal: &UnixDatagram,
    meta_cache: &mut UnitMetaCache,
) {
    for item in items {
        emit_suppressed(journal, meta_cache, &item);
    }
}

fn emit_suppressed(
    journal: &UnixDatagram,
    meta_cache: &mut UnitMetaCache,
    item: &SuppressedSummary,
) {
    let proto = proto_name(item.protocol);
    let family = family_name(item.family);
    let msg = format!(
        "suppressed {} repeated refused bind(s) on {proto} port {} ({family}): port is not declared with PORT",
        item.count, item.port
    );
    if item.unit.is_empty() {
        eprintln!("cix-refusals: {msg}");
        return;
    }
    let meta = meta_cache.lookup(&item.unit, Instant::now());
    send_journal(
        journal, &item.unit, &meta, proto, family, item.port, None, &msg,
    );
}

#[allow(clippy::too_many_arguments)]
fn send_journal(
    journal: &UnixDatagram,
    unit: &str,
    meta: &UnitMeta,
    proto: &str,
    family: &str,
    port: u16,
    pid: Option<u32>,
    message: &str,
) {
    let mut payload = format!(
        "MESSAGE={message}\nPRIORITY=4\nSYSLOG_IDENTIFIER=cix-refusals\nOBJECT_SYSTEMD_UNIT={unit}\nCIX_BIND_PROTO={proto}\nCIX_BIND_FAMILY={family}\nCIX_BIND_PORT={port}\n"
    );
    if let Some(pid) = pid {
        payload.push_str(&format!("OBJECT_PID={pid}\n"));
    }
    if let Some(comp) = meta.composite.as_deref() {
        payload.push_str(&format!("CIX_COMPOSITE={comp}\n"));
    }
    if let Some(svc) = meta.service.as_deref() {
        payload.push_str(&format!("CIX_SERVICE={svc}\n"));
    }
    let target = meta
        .namespace
        .as_deref()
        .map(|ns| format!("/run/systemd/journal.{ns}/socket"))
        .filter(|path| Path::new(path).exists());
    let sock = target.as_deref().unwrap_or(DEFAULT_JOURNAL_SOCKET);
    let _ = journal.send_to(payload.as_bytes(), sock);
}

fn format_refusal_message(unit: &str, proto: &str, port: u16, family: &str, pid: u32) -> String {
    let target = if unit.is_empty() { "<unknown>" } else { unit };
    let hint = if proto == "udp" && port == 0 {
        "explicit UDP bind to port 0 is refused; declare a UDP port with PORT"
    } else {
        "port is not declared with PORT"
    };
    format!(
        "refused bind on {proto} port {port} ({family}, pid {pid}, unit {target}): {hint} (refused by cgroup BPF, normally SocketBindDeny=)"
    )
}

fn decode_unit(bytes: &[u8; 256]) -> String {
    let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    bytes[..end].escape_ascii().to_string()
}

fn proto_name(proto: u16) -> &'static str {
    match proto {
        6 => "tcp",
        17 => "udp",
        132 => "sctp",
        _ => "other",
    }
}

fn family_name(family: u16) -> &'static str {
    match family {
        2 => "ipv4",
        10 => "ipv6",
        _ => "unknown",
    }
}

fn report_lost(lost: &Array<MapData, u64>, reported: &mut u64) {
    if let Ok(total) = lost.get(&0, 0) {
        if total > *reported {
            eprintln!(
                "cix-refusals: {} refused binds were lost (ring buffer full)",
                total - *reported
            );
            *reported = total;
        }
    }
}

fn check_ftrace_enabled(path: &Path) -> std::result::Result<(), String> {
    let val = fs::read_to_string(path).map_err(|e| format!("reading {}: {e}", path.display()))?;
    if val.trim() != "1" {
        return Err(format!(
            "kernel.ftrace_enabled is off ({}), so refused binds cannot be observed",
            val.trim()
        ));
    }
    Ok(())
}

fn load_btf(override_path: Option<&Path>) -> std::result::Result<Btf, String> {
    let ctx = "requires a kernel built with CONFIG_DEBUG_INFO_BTF=y";
    match override_path {
        Some(p) => Btf::parse_file(p, Endianness::default())
            .map_err(|e| format!("kernel BTF is unavailable ({}): {e}; {ctx}", p.display())),
        None => Btf::from_sys_fs().map_err(|e| {
            format!("kernel BTF is unavailable (/sys/kernel/btf/vmlinux): {e}; {ctx}")
        }),
    }
}

fn resolve_bpf_object(explicit: Option<PathBuf>) -> Result<PathBuf> {
    if let Some(path) = explicit {
        ensure!(path.is_file(), "BPF object not found at {}", path.display());
        return Ok(path);
    }
    if let Ok(exe) = env::current_exe() {
        if let Some(p) = exe.parent().and_then(Path::parent) {
            let candidate = p.join("share/cix/refusals.bpf.o");
            if candidate.is_file() {
                return Ok(candidate);
            }
        }
    }
    bail!("prebuilt BPF object for cix-refusals not found; set CIX_REFUSALS_BPF")
}

fn notify_ready() {
    let Some(sock) = env::var_os("NOTIFY_SOCKET") else {
        return;
    };
    let Some(path) = sock.to_str() else { return };
    if let Ok(dgram) = UnixDatagram::unbound() {
        if let Some(rest) = path.strip_prefix('@') {
            if let Ok(addr) = SocketAddr::from_abstract_name(rest.as_bytes()) {
                let _ = dgram.send_to_addr(b"READY=1", &addr);
            }
        } else {
            let _ = dgram.send_to(b"READY=1", path);
        }
    }
}

// ---------------------------------------------------------------------------
// Per-(unit, protocol, port) rate limiter & unit journal metadata cache
// ---------------------------------------------------------------------------

#[derive(Debug, PartialEq, Eq)]
struct SuppressedSummary {
    unit: String,
    protocol: u16,
    port: u16,
    family: u16,
    count: u64,
}

struct RateEntry {
    started: Instant,
    family: u16,
    suppressed: u64,
}

struct RateLimiter {
    window: Duration,
    entries: HashMap<(String, u16, u16), RateEntry>,
}

impl RateLimiter {
    fn new(window: Duration) -> Self {
        Self {
            window,
            entries: HashMap::new(),
        }
    }

    fn record(
        &mut self,
        unit: &str,
        protocol: u16,
        port: u16,
        family: u16,
        now: Instant,
    ) -> (bool, Option<SuppressedSummary>) {
        let key = (unit.to_owned(), protocol, port);
        if let Some(entry) = self.entries.get_mut(&key) {
            if now.saturating_duration_since(entry.started) < self.window {
                entry.suppressed = entry.suppressed.saturating_add(1);
                return (false, None);
            }
            let summary = (entry.suppressed > 0).then(|| SuppressedSummary {
                unit: key.0.clone(),
                protocol,
                port,
                family: entry.family,
                count: entry.suppressed,
            });
            entry.started = now;
            entry.family = family;
            entry.suppressed = 0;
            return (true, summary);
        }
        let mut flushed = None;
        if self.entries.len() >= MAX_RATE_KEYS {
            flushed = self.evict_oldest();
        }
        self.entries.insert(
            key,
            RateEntry {
                started: now,
                family,
                suppressed: 0,
            },
        );
        (true, flushed)
    }

    fn evict_oldest(&mut self) -> Option<SuppressedSummary> {
        let oldest = self
            .entries
            .iter()
            .min_by_key(|(_, e)| e.started)
            .map(|(k, _)| k.clone())?;
        let entry = self.entries.remove(&oldest)?;
        (entry.suppressed > 0).then_some(SuppressedSummary {
            unit: oldest.0,
            protocol: oldest.1,
            port: oldest.2,
            family: entry.family,
            count: entry.suppressed,
        })
    }

    fn drain_expired(&mut self, now: Instant) -> Vec<SuppressedSummary> {
        let mut out = Vec::new();
        self.entries.retain(|key, entry| {
            if now.saturating_duration_since(entry.started) < self.window {
                return true;
            }
            if entry.suppressed > 0 {
                out.push(SuppressedSummary {
                    unit: key.0.clone(),
                    protocol: key.1,
                    port: key.2,
                    family: entry.family,
                    count: entry.suppressed,
                });
            }
            false
        });
        out
    }

    fn drain_all(&mut self) -> Vec<SuppressedSummary> {
        self.entries
            .drain()
            .filter_map(|(key, entry)| {
                (entry.suppressed > 0).then_some(SuppressedSummary {
                    unit: key.0,
                    protocol: key.1,
                    port: key.2,
                    family: entry.family,
                    count: entry.suppressed,
                })
            })
            .collect()
    }
}

#[derive(Clone, Default)]
struct UnitMeta {
    composite: Option<String>,
    service: Option<String>,
    namespace: Option<String>,
}

#[derive(Default)]
struct UnitMetaCache {
    entries: HashMap<String, (Instant, UnitMeta)>,
}

impl UnitMetaCache {
    fn lookup(&mut self, unit: &str, now: Instant) -> UnitMeta {
        if let Some((at, meta)) = self.entries.get(unit) {
            if now.saturating_duration_since(*at) < META_TTL {
                return meta.clone();
            }
        }
        let meta = query_unit_meta(unit);
        if self.entries.len() >= MAX_META_ENTRIES {
            self.entries
                .retain(|_, (at, _)| now.saturating_duration_since(*at) < META_TTL);
            if self.entries.len() >= MAX_META_ENTRIES {
                self.entries.clear();
            }
        }
        self.entries.insert(unit.to_owned(), (now, meta.clone()));
        meta
    }
}

fn query_unit_meta(unit: &str) -> UnitMeta {
    if !unit.starts_with("cix-") || unit.contains('/') || unit.contains("..") {
        return UnitMeta::default();
    }
    for dir in [
        "/run/systemd/system",
        "/run/systemd/transient",
        "/etc/systemd/system",
    ] {
        if let Ok(text) = fs::read_to_string(Path::new(dir).join(unit)) {
            return parse_unit_meta(&text);
        }
    }
    UnitMeta::default()
}

fn parse_unit_meta(output: &str) -> UnitMeta {
    let mut meta = UnitMeta::default();
    for line in output.lines() {
        if let Some(fields) = line.strip_prefix("LogExtraFields=") {
            for token in fields.split_whitespace() {
                if let Some(v) = token.strip_prefix("CIX_COMPOSITE=") {
                    meta.composite = Some(v.as_bytes().escape_ascii().to_string());
                } else if let Some(v) = token.strip_prefix("CIX_SERVICE=") {
                    meta.service = Some(v.as_bytes().escape_ascii().to_string());
                }
            }
        } else if let Some(ns) = line.strip_prefix("LogNamespace=") {
            let ns = ns.trim();
            if !ns.is_empty()
                && ns
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_' || b == b'.')
            {
                meta.namespace = Some(ns.to_owned());
            }
        }
    }
    meta
}

struct SignalGuard {
    fd: OwnedFd,
    previous: libc::sigset_t,
}

impl SignalGuard {
    fn new() -> Result<Self> {
        unsafe {
            let (mut mask, mut previous): (libc::sigset_t, libc::sigset_t) =
                (mem::zeroed(), mem::zeroed());
            libc::sigemptyset(&mut mask);
            libc::sigaddset(&mut mask, libc::SIGINT);
            libc::sigaddset(&mut mask, libc::SIGTERM);
            ensure!(
                libc::sigprocmask(libc::SIG_BLOCK, &mask, &mut previous) == 0,
                io::Error::last_os_error()
            );
            let raw = libc::signalfd(-1, &mask, libc::SFD_CLOEXEC | libc::SFD_NONBLOCK);
            if raw < 0 {
                let err = io::Error::last_os_error();
                libc::sigprocmask(libc::SIG_SETMASK, &previous, ptr::null_mut());
                return Err(err).context("creating signalfd");
            }
            Ok(Self {
                fd: OwnedFd::from_raw_fd(raw),
                previous,
            })
        }
    }
}

impl Drop for SignalGuard {
    fn drop(&mut self) {
        unsafe { libc::sigprocmask(libc::SIG_SETMASK, &self.previous, ptr::null_mut()) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escapes_terminal_control_sequences_in_unit_names() {
        let mut buf = [0u8; 256];
        let raw = b"\x1b[2J\x1b]0;owned\x07x.service";
        buf[..raw.len()].copy_from_slice(raw);
        let unit = decode_unit(&buf);
        assert!(!unit.contains('\x1b') && !unit.contains('\x07'));
        assert_eq!(unit, r"\x1b[2J\x1b]0;owned\x07x.service");
    }

    #[test]
    fn refusal_message_names_protocol_port_and_remediation() {
        let tcp = format_refusal_message("web.service", "tcp", 18081, "ipv4", 42);
        assert!(
            tcp.contains("tcp port 18081") && tcp.contains("PORT") && tcp.contains("cgroup BPF")
        );
        let udp0 = format_refusal_message("web.service", "udp", 0, "ipv4", 42);
        assert!(udp0.contains("udp port 0") && udp0.contains("PORT"));
    }

    #[test]
    fn rate_limiter_suppresses_repeats_and_reports_count() {
        let mut rl = RateLimiter::new(Duration::from_secs(10));
        let t0 = Instant::now();
        assert_eq!(rl.record("a.service", 6, 8080, 2, t0), (true, None));
        assert_eq!(
            rl.record("a.service", 6, 8080, 2, t0 + Duration::from_secs(1)),
            (false, None)
        );
        assert_eq!(
            rl.record("a.service", 6, 8080, 2, t0 + Duration::from_secs(2)),
            (false, None)
        );
        // Different port is tracked independently.
        assert_eq!(
            rl.record("a.service", 6, 8081, 2, t0 + Duration::from_secs(2)),
            (true, None)
        );
        let expired = rl.drain_expired(t0 + Duration::from_secs(11));
        assert_eq!(
            expired,
            vec![SuppressedSummary {
                unit: "a.service".into(),
                protocol: 6,
                port: 8080,
                family: 2,
                count: 2,
            }]
        );
    }

    #[test]
    fn parses_compose_log_extra_fields_and_namespace() {
        let meta = parse_unit_meta(
            "LogExtraFields=CIX_COMPOSITE=stack CIX_SERVICE=web CIX_ITEM=/nix/store/x\nLogNamespace=cix-stack\n",
        );
        assert_eq!(meta.composite.as_deref(), Some("stack"));
        assert_eq!(meta.service.as_deref(), Some("web"));
        assert_eq!(meta.namespace.as_deref(), Some("cix-stack"));
    }

    #[test]
    fn missing_btf_and_ftrace_off_report_clear_errors() {
        let err = load_btf(Some(Path::new("/nonexistent/btf/vmlinux"))).unwrap_err();
        assert!(err.contains("kernel BTF is unavailable") && err.contains("CONFIG_DEBUG_INFO_BTF"));
        let dir = tempfile::tempdir().unwrap();
        let sysctl = dir.path().join("ftrace_enabled");
        fs::write(&sysctl, "0\n").unwrap();
        assert!(check_ftrace_enabled(&sysctl)
            .unwrap_err()
            .contains("ftrace_enabled is off"));
        fs::write(&sysctl, "1\n").unwrap();
        check_ftrace_enabled(&sysctl).unwrap();
    }
}
