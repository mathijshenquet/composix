//! Internal daemon (`cix-refusals.service`) that writes each bind refused to a
//! cix unit (normally by `SocketBindDeny=`) to the journal of that unit.
//!
//! Needs Linux 6.7 or newer with BTF and `kernel.ftrace_enabled=1`. Tested on
//! `x86_64`; expected to work on `aarch64` (untested). The BPF program picks
//! the outermost unit from the cgroup root, filters to `cix-*` units, and
//! enforces per-port and per-unit rate limits (skipped repeat counts appear on
//! the next refusal from that unit; trailing repeats that stop do not emit a
//! separate summary). Nothing is pinned, so all BPF state goes away with the
//! process, whatever ends it.

use std::{env, fs, io, os::fd::AsRawFd, os::unix::net::UnixDatagram, path::Path, ptr};

use anyhow::{ensure, Context, Result};
use aya::{maps::RingBuf, programs::FExit, Btf, Ebpf, EbpfLoader};

const HOOK: &str = "__cgroup_bpf_run_filter_sock_addr";
const FTRACE_SYSCTL: &str = "/proc/sys/kernel/ftrace_enabled";
const EX_CONFIG: i32 = 78; // SuccessExitStatus= in nix/refusals-module.nix
const FTRACE_CHECK_MS: libc::c_int = 5000;

/// Matches `struct refusal_event` in `crates/cix-run/bpf/refusals.bpf.c`.
#[repr(C)]
#[derive(Clone, Copy)]
struct RefusalEvent {
    skipped: u64,
    pid: u32,
    family: u16,
    protocol: u16,
    port: u16,
    last: u16,
    unit: [u8; 256],
}

pub fn run() -> Result<()> {
    let object = env::var_os("CIX_REFUSALS_BPF").context("CIX_REFUSALS_BPF is not set")?;
    let object = fs::read(&object).with_context(|| format!("reading {}", object.display()))?;
    let mut bpf = match check_ftrace(Path::new(FTRACE_SYSCTL)).and_then(|()| attach(&object)) {
        Ok(bpf) => bpf,
        Err(reason) => stay_down(&reason),
    };
    let mut ring = RingBuf::try_from(bpf.take_map("events").context("missing `events` map")?)?;
    let journal = UnixDatagram::unbound().context("creating the journal socket")?;
    eprintln!("cix-refusals: watching refused binds of cix units");
    loop {
        while let Some(item) = ring.next() {
            ensure!(
                item.len() == size_of::<RefusalEvent>(),
                "unexpected refusal event size {}",
                item.len()
            );
            report(&journal, &unsafe {
                ptr::read_unaligned(item.as_ptr() as *const RefusalEvent)
            });
        }
        let mut fd = libc::pollfd {
            fd: ring.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        if unsafe { libc::poll(&mut fd, 1, FTRACE_CHECK_MS) } < 0 {
            return Err(io::Error::last_os_error()).context("polling the ring buffer");
        }
        if let Err(reason) = check_ftrace(Path::new(FTRACE_SYSCTL)) {
            stay_down(&reason);
        }
    }
}

fn stay_down(reason: &anyhow::Error) -> ! {
    eprintln!("cix-refusals: refused binds are not logged on this host: {reason:#}");
    std::process::exit(EX_CONFIG)
}

fn check_ftrace(path: &Path) -> Result<()> {
    let value = fs::read_to_string(path).with_context(|| path.display().to_string())?;
    ensure!(value.trim() == "1", "kernel.ftrace_enabled is off");
    Ok(())
}

fn attach(object: &[u8]) -> Result<Ebpf> {
    let btf = Btf::from_sys_fs().context("the kernel has no BTF (CONFIG_DEBUG_INFO_BTF)")?;
    let mut bpf = EbpfLoader::new()
        .btf(Some(&btf))
        .load(object)
        .context("loading the BPF object")?;
    let program: &mut FExit = bpf
        .program_mut("on_sock_addr")
        .context("the BPF object has no `on_sock_addr`")?
        .try_into()?;
    program
        .load(HOOK, &btf)
        .with_context(|| format!("no usable `{HOOK}` (needs Linux 6.7)"))?;
    program
        .attach()
        .with_context(|| format!("attaching to `{HOOK}`"))?;
    drop(btf);
    // The parsed kernel BTF is about 27 MiB; give it back.
    #[cfg(target_env = "gnu")]
    unsafe {
        libc::malloc_trim(0);
    }
    Ok(bpf)
}

fn report(journal: &UnixDatagram, event: &RefusalEvent) {
    let end = event.unit.iter().position(|&b| b == 0).unwrap_or(0);
    let Ok(unit) = std::str::from_utf8(&event.unit[..end]) else {
        return;
    };
    if unit.is_empty() || unit.contains(['/', '\n', '\r']) {
        return;
    }
    let (fields, namespace) = unit_metadata(unit);
    let socket = match namespace {
        Some(namespace) => format!("/run/systemd/journal.{namespace}/socket"),
        None => "/run/systemd/journal/socket".into(),
    };
    let text = message(event);
    let entry = format!(
        "MESSAGE={text}\nPRIORITY=4\nSYSLOG_IDENTIFIER=cix-refusals\nOBJECT_SYSTEMD_UNIT={unit}\n{fields}"
    );
    if let Err(error) = journal.send_to(entry.as_bytes(), &socket) {
        eprintln!(
            "cix-refusals: {}: {text} ({socket}: {error})",
            unit.as_bytes().escape_ascii()
        );
    }
}

fn message(event: &RefusalEvent) -> String {
    let protocol = match event.protocol {
        6 => "tcp".to_owned(),
        17 => "udp".to_owned(),
        other => format!("protocol {other}"),
    };
    let family = if event.family == 10 { "ipv6" } else { "ipv4" };
    let mut text = format!(
        "refused bind on {protocol} port {} ({family}, pid {}): the port is not declared with PORT",
        event.port, event.pid
    );
    if event.skipped > 0 {
        text += &format!("; {} earlier refusals were not shown", event.skipped);
    }
    if event.last != 0 {
        text += "; further refusals are not shown for up to 10 s";
    }
    text
}

/// The `LogExtraFields=` that `cix logs` selects on, and the journal namespace.
fn unit_metadata(unit: &str) -> (String, Option<String>) {
    let text = [
        "/run/systemd/system",
        "/run/systemd/transient",
        "/etc/systemd/system",
    ]
    .iter()
    .find_map(|dir| fs::read_to_string(Path::new(dir).join(unit)).ok())
    .unwrap_or_default();
    parse_unit_metadata(&text)
}

fn parse_unit_metadata(text: &str) -> (String, Option<String>) {
    let fields = text
        .lines()
        .filter_map(|line| line.strip_prefix("LogExtraFields="))
        .flat_map(str::split_whitespace)
        .filter(|field| field.starts_with("CIX_"))
        .map(|field| format!("{field}\n"))
        .collect();
    let namespace = text
        .lines()
        .find_map(|line| line.strip_prefix("LogNamespace="))
        .map(str::to_owned);
    (fields, namespace)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_refusal_messages_with_skipped_and_budget_markers() {
        let mut ev = RefusalEvent {
            skipped: 0,
            pid: 99,
            family: 2,
            protocol: 17,
            port: 0,
            last: 0,
            unit: [0; 256],
        };
        assert_eq!(
            message(&ev),
            "refused bind on udp port 0 (ipv4, pid 99): the port is not declared with PORT"
        );
        ev.protocol = 6;
        ev.family = 10;
        ev.port = 18081;
        ev.skipped = 42;
        ev.last = 1;
        assert_eq!(
            message(&ev),
            "refused bind on tcp port 18081 (ipv6, pid 99): the port is not declared with PORT; 42 earlier refusals were not shown; further refusals are not shown for up to 10 s"
        );
    }

    #[test]
    fn parses_single_and_multi_line_log_extra_fields_and_namespace() {
        let compose = "LogExtraFields=CIX_COMPOSITE=sb CIX_SERVICE=web-api CIX_ITEM=/nix/store/x\nLogNamespace=cix-sb\n";
        let (fields, ns) = parse_unit_metadata(compose);
        assert_eq!(
            fields,
            "CIX_COMPOSITE=sb\nCIX_SERVICE=web-api\nCIX_ITEM=/nix/store/x\n"
        );
        assert_eq!(ns.as_deref(), Some("cix-sb"));

        let transient = "LogExtraFields=CIX_COMPOSITE=run\nLogExtraFields=CIX_SERVICE=web\n";
        let (fields, ns) = parse_unit_metadata(transient);
        assert_eq!(fields, "CIX_COMPOSITE=run\nCIX_SERVICE=web\n");
        assert_eq!(ns, None);
    }

    #[test]
    fn check_ftrace_rejects_disabled_sysctl() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ftrace_enabled");
        fs::write(&path, "0\n").unwrap();
        assert!(check_ftrace(&path).unwrap_err().to_string().contains("off"));
        fs::write(&path, "1\n").unwrap();
        check_ftrace(&path).unwrap();
    }
}
