//! Live on-demand observation of refused `SocketBindDeny=` binds via BPF `fexit`.
//!
//! Attaches a prebuilt BPF object (`CIX_REFUSALS_BPF`) to the kernel's
//! `__cgroup_bpf_run_filter_sock_addr` hook using raw `bpf(2)` syscalls and
//! runtime `/sys/kernel/btf/vmlinux` introspection. No `libbpf`, compiler, or
//! kernel headers are required at runtime, and nothing is pinned in `bpffs` so
//! the kernel detaches and unloads everything automatically on exit.

use std::{
    ffi::CStr,
    fs,
    io::{self, Write},
    mem::{self, size_of},
    os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd},
    path::{Path, PathBuf},
    ptr,
    sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
};

use anyhow::{anyhow, bail, Context, Result};

const DEFAULT_BTF_PATH: &str = "/sys/kernel/btf/vmlinux";
const TARGET_SYMBOL: &str = "__cgroup_bpf_run_filter_sock_addr";
const PROG_SECTION: &str = "fexit/__cgroup_bpf_run_filter_sock_addr";
const REL_SECTION: &str = ".relfexit/__cgroup_bpf_run_filter_sock_addr";

// Linux UAPI BPF constants (`include/uapi/linux/bpf.h`).
const BPF_MAP_CREATE: libc::c_long = 0;
const BPF_MAP_UPDATE_ELEM: libc::c_long = 2;
const BPF_PROG_LOAD: libc::c_long = 5;
const BPF_LINK_CREATE: libc::c_long = 28;
const BPF_MAP_TYPE_ARRAY: u32 = 2;
const BPF_MAP_TYPE_RINGBUF: u32 = 27;
const BPF_PROG_TYPE_TRACING: u32 = 26;
const BPF_TRACE_FEXIT: u32 = 25;
const BPF_PSEUDO_MAP_FD: u8 = 1;
const BPF_RINGBUF_BUSY_BIT: u32 = 1 << 31;
const BPF_RINGBUF_DISCARD_BIT: u32 = 1 << 30;
const RINGBUF_SIZE: usize = 65_536; // power of 2; multiple of 4 KiB and 64 KiB page sizes

// ELF64 constants.
const EM_BPF: u16 = 247;
const R_BPF_64_64: u32 = 1;

// BTF constants (`include/uapi/linux/btf.h`).
const BTF_MAGIC: u16 = 0xeb9f;
const BTF_KIND_INT: u32 = 1;
const BTF_KIND_ARRAY: u32 = 3;
const BTF_KIND_STRUCT: u32 = 4;
const BTF_KIND_UNION: u32 = 5;
const BTF_KIND_ENUM: u32 = 6;
const BTF_KIND_FUNC: u32 = 12;
const BTF_KIND_FUNC_PROTO: u32 = 13;
const BTF_KIND_VAR: u32 = 14;
const BTF_KIND_DATASEC: u32 = 15;
const BTF_KIND_DECL_TAG: u32 = 17;
const BTF_KIND_ENUM64: u32 = 19;

// Signal-handler flag (canonical acceptable static): set by SIGINT/SIGTERM so
// the epoll loop exits cleanly and drops all owned BPF file descriptors.
static STOP_REQUESTED: AtomicBool = AtomicBool::new(false);

extern "C" fn handle_stop_signal(_sig: libc::c_int) {
    STOP_REQUESTED.store(true, Ordering::SeqCst);
}

#[derive(Debug, Clone)]
pub struct RefusalsOptions {
    pub unit: Option<String>,
    pub bpf: Option<PathBuf>,
    pub btf: Option<PathBuf>,
}

/// Must match `struct refusal_config` in `crates/cix-run/bpf/refusals.bpf.c`.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RefusalConfig {
    cgroup_inet4_bind: u32,
    cgroup_inet6_bind: u32,
    off_sk_protocol: u32,
    off_sk_cgrp: u32,
    off_cgrp_kn: u32,
    off_kn_name: u32,
    off_kn_parent: u32,
    off_sin_port: u32,
    off_sin6_port: u32,
    reserved: u32,
}

/// Must match `struct refusal_event` in `crates/cix-run/bpf/refusals.bpf.c`.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct RawRefusalEvent {
    pid: u32,
    family: u16,
    protocol: u16,
    port: u16,
    _pad: u16,
    unit: [u8; 128],
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct RefusalEvent {
    pid: u32,
    family: u16,
    protocol: u16,
    port: u16,
    unit: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct KernelLayout {
    attach_btf_id: u32,
    config: RefusalConfig,
}

pub fn run(options: RefusalsOptions) -> Result<()> {
    if unsafe { libc::geteuid() } != 0 {
        bail!("cix refusals requires root (run with sudo)");
    }

    let bpf_path = resolve_bpf_object(options.bpf)?;
    let elf_bytes = fs::read(&bpf_path)
        .with_context(|| format!("reading BPF object {}", bpf_path.display()))?;
    let mut program = extract_bpf_program(&elf_bytes)
        .with_context(|| format!("parsing BPF object {}", bpf_path.display()))?;

    let btf_path = options
        .btf
        .unwrap_or_else(|| PathBuf::from(DEFAULT_BTF_PATH));
    let btf_bytes = load_vmlinux_btf(&btf_path)?;
    let layout = resolve_kernel_layout(&btf_bytes)?;

    let config_map = bpf_map_create(
        BPF_MAP_TYPE_ARRAY,
        size_of::<u32>() as u32,
        size_of::<RefusalConfig>() as u32,
        1,
    )
    .context("creating BPF config map")?;
    bpf_map_update_config(config_map.as_raw_fd(), &layout.config)
        .context("populating BPF config map")?;

    let events_map = bpf_map_create(BPF_MAP_TYPE_RINGBUF, 0, 0, RINGBUF_SIZE as u32)
        .context("creating BPF ring buffer map")?;

    program.patch_map_fds(config_map.as_raw_fd(), events_map.as_raw_fd())?;

    let prog_fd = bpf_prog_load_fexit(&program.insns, layout.attach_btf_id)
        .context("loading BPF fexit program")?;
    let _link_fd = bpf_link_create_fexit(prog_fd.as_raw_fd())
        .with_context(|| format!("attaching BPF fexit link to {TARGET_SYMBOL}"))?;

    let ring = RingBuffer::new(events_map.as_raw_fd(), RINGBUF_SIZE)?;
    let epoll_fd = create_epoll_for_fd(events_map.as_raw_fd())?;

    install_signal_handlers()?;

    let mut stderr = io::stderr().lock();
    match &options.unit {
        Some(unit) => writeln!(stderr, "watching refused binds for {unit} (Ctrl-C to stop)")?,
        None => writeln!(stderr, "watching refused binds (Ctrl-C to stop)")?,
    }
    stderr.flush()?;
    drop(stderr);

    let mut stdout = io::stdout().lock();
    let mut evs = [libc::epoll_event { events: 0, u64: 0 }; 4];

    while !STOP_REQUESTED.load(Ordering::SeqCst) {
        ring.drain(|raw| {
            let ev = decode_event(raw);
            if matches_unit_filter(&ev.unit, options.unit.as_deref()) {
                let _ = writeln!(stdout, "{}", format_event(&ev));
                let _ = stdout.flush();
            }
        });
        if STOP_REQUESTED.load(Ordering::SeqCst) {
            break;
        }
        let rc = unsafe { libc::epoll_wait(epoll_fd.as_raw_fd(), evs.as_mut_ptr(), 4, 200) };
        if rc < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err).context("waiting on BPF ring buffer");
        }
    }

    // Drain any final events queued before shutdown.
    ring.drain(|raw| {
        let ev = decode_event(raw);
        if matches_unit_filter(&ev.unit, options.unit.as_deref()) {
            let _ = writeln!(stdout, "{}", format_event(&ev));
            let _ = stdout.flush();
        }
    });

    Ok(())
}

fn resolve_bpf_object(explicit: Option<PathBuf>) -> Result<PathBuf> {
    if let Some(path) = explicit {
        if path.is_file() {
            return Ok(path);
        }
        bail!(
            "BPF object not found at {} (from --bpf / CIX_REFUSALS_BPF)",
            path.display()
        );
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(prefix) = exe.parent().and_then(Path::parent) {
            let candidate = prefix.join("share/cix/refusals.bpf.o");
            if candidate.is_file() {
                return Ok(candidate);
            }
        }
    }
    bail!(
        "prebuilt BPF object for `cix refusals` was not found; run the flake-built `cix` binary or set CIX_REFUSALS_BPF"
    )
}

fn load_vmlinux_btf(path: &Path) -> Result<Vec<u8>> {
    match fs::read(path) {
        Ok(bytes) => Ok(bytes),
        Err(err) if err.kind() == io::ErrorKind::NotFound => bail!(
            "kernel BTF is unavailable ({} not found); `cix refusals` requires a kernel built with CONFIG_DEBUG_INFO_BTF=y",
            path.display()
        ),
        Err(err) => Err(err).with_context(|| format!("reading kernel BTF at {}", path.display())),
    }
}

fn install_signal_handlers() -> Result<()> {
    STOP_REQUESTED.store(false, Ordering::SeqCst);
    let mut sa: libc::sigaction = unsafe { mem::zeroed() };
    sa.sa_sigaction = handle_stop_signal as *const () as libc::sighandler_t;
    // Omit SA_RESTART so epoll_wait wakes immediately with EINTR on Ctrl-C / SIGTERM.
    sa.sa_flags = 0;
    unsafe {
        libc::sigemptyset(&mut sa.sa_mask);
        if libc::sigaction(libc::SIGINT, &sa, ptr::null_mut()) != 0 {
            return Err(io::Error::last_os_error()).context("installing SIGINT handler");
        }
        if libc::sigaction(libc::SIGTERM, &sa, ptr::null_mut()) != 0 {
            return Err(io::Error::last_os_error()).context("installing SIGTERM handler");
        }
    }
    Ok(())
}

fn decode_event(raw: &RawRefusalEvent) -> RefusalEvent {
    let nul = raw
        .unit
        .iter()
        .position(|&b| b == 0)
        .unwrap_or(raw.unit.len());
    let unit = String::from_utf8_lossy(&raw.unit[..nul]).into_owned();
    RefusalEvent {
        pid: raw.pid,
        family: raw.family,
        protocol: raw.protocol,
        port: raw.port,
        unit,
    }
}

fn matches_unit_filter(unit: &str, filter: Option<&str>) -> bool {
    let Some(filter) = filter else {
        return true;
    };
    if unit == filter {
        return true;
    }
    if !filter.contains('.') {
        return unit.strip_suffix(".service") == Some(filter);
    }
    false
}

fn format_event(ev: &RefusalEvent) -> String {
    let proto = match ev.protocol {
        6 => "tcp",
        17 => "udp",
        132 => "sctp",
        _ => "other",
    };
    let family = match ev.family {
        2 => "ipv4",
        10 => "ipv6",
        _ => "unknown",
    };
    let unit = if ev.unit.is_empty() {
        "<unknown>"
    } else {
        ev.unit.as_str()
    };
    format!("{unit} {proto} {} ({family}, pid {})", ev.port, ev.pid)
}

// ---------------------------------------------------------------------------
// Minimal ELF64 reader for clang-compiled BPF object + map-fd relocations
// ---------------------------------------------------------------------------

struct ExtractedProgram {
    insns: Vec<u8>,
    map_relocs: Vec<(usize, String)>,
}

impl ExtractedProgram {
    fn patch_map_fds(&mut self, config_fd: RawFd, events_fd: RawFd) -> Result<()> {
        let mut saw_config = false;
        let mut saw_events = false;
        for (offset, name) in &self.map_relocs {
            let fd = match name.as_str() {
                "config" => {
                    saw_config = true;
                    config_fd
                }
                "events" => {
                    saw_events = true;
                    events_fd
                }
                other => bail!("unexpected BPF map relocation symbol {other:?}"),
            };
            if *offset + 16 > self.insns.len() || *offset % 8 != 0 {
                bail!("invalid BPF relocation offset {offset}");
            }
            // BPF LD_IMM64 instruction: byte 1 holds (src_reg << 4) | dst_reg; bytes 4..8 hold imm.
            self.insns[*offset + 1] = (self.insns[*offset + 1] & 0x0f) | (BPF_PSEUDO_MAP_FD << 4);
            self.insns[*offset + 4..*offset + 8].copy_from_slice(&(fd as i32).to_le_bytes());
        }
        if !saw_config || !saw_events {
            bail!(
                "BPF object is missing expected map relocations (config={saw_config}, events={saw_events})"
            );
        }
        Ok(())
    }
}

fn extract_bpf_program(elf: &[u8]) -> Result<ExtractedProgram> {
    if elf.len() < 64 || &elf[0..4] != b"\x7fELF" {
        bail!("not an ELF file");
    }
    if elf[4] != 2 || elf[5] != 1 {
        bail!("expected 64-bit little-endian ELF");
    }
    let machine = read_u16(elf, 18)?;
    if machine != EM_BPF {
        bail!("unexpected ELF machine {machine} (expected EM_BPF={EM_BPF})");
    }

    let shoff = read_u64(elf, 40)? as usize;
    let shentsize = read_u16(elf, 58)? as usize;
    let shnum = read_u16(elf, 60)? as usize;
    let shstrndx = read_u16(elf, 62)? as usize;
    if shentsize < 64 || shstrndx >= shnum {
        bail!("invalid ELF section header table");
    }

    let section_slice = |index: usize| -> Result<(u32, usize, usize)> {
        let base = shoff
            .checked_add(index.checked_mul(shentsize).context("shoff overflow")?)
            .context("shoff overflow")?;
        let name_off = read_u32(elf, base)?;
        let offset = read_u64(elf, base + 24)? as usize;
        let size = read_u64(elf, base + 32)? as usize;
        if offset.checked_add(size).is_none_or(|end| end > elf.len()) {
            bail!("ELF section {index} exceeds file bounds");
        }
        Ok((name_off, offset, size))
    };

    let (_, shstr_off, shstr_size) = section_slice(shstrndx)?;
    let shstr = &elf[shstr_off..shstr_off + shstr_size];

    let mut prog_sec = None;
    let mut rel_sec = None;
    let mut sym_sec = None;
    let mut str_sec = None;

    for i in 0..shnum {
        let (name_off, off, size) = section_slice(i)?;
        let name = cstr_at(shstr, name_off as usize)?;
        match name {
            PROG_SECTION => prog_sec = Some(&elf[off..off + size]),
            REL_SECTION => rel_sec = Some(&elf[off..off + size]),
            ".symtab" => sym_sec = Some(&elf[off..off + size]),
            ".strtab" => str_sec = Some(&elf[off..off + size]),
            _ => {}
        }
    }

    let prog = prog_sec.with_context(|| format!("ELF section {PROG_SECTION:?} not found"))?;
    if prog.is_empty() || prog.len() % 8 != 0 {
        bail!("BPF program section has invalid size {}", prog.len());
    }
    let rels = rel_sec.with_context(|| format!("ELF section {REL_SECTION:?} not found"))?;
    let syms = sym_sec.context("ELF section \".symtab\" not found")?;
    let strs = str_sec.context("ELF section \".strtab\" not found")?;

    let mut map_relocs = Vec::new();
    for chunk in rels.chunks_exact(16) {
        let r_offset = read_u64(chunk, 0)? as usize;
        let r_info = read_u64(chunk, 8)?;
        let r_type = (r_info & 0xffff_ffff) as u32;
        let sym_idx = (r_info >> 32) as usize;
        if r_type != R_BPF_64_64 {
            bail!("unsupported BPF relocation type {r_type}");
        }
        let sym_base = sym_idx.checked_mul(24).context("symtab overflow")?;
        if sym_base + 24 > syms.len() {
            bail!("relocation references out-of-range symbol {sym_idx}");
        }
        let st_name = read_u32(syms, sym_base)? as usize;
        let name = cstr_at(strs, st_name)?.to_owned();
        map_relocs.push((r_offset, name));
    }

    Ok(ExtractedProgram {
        insns: prog.to_vec(),
        map_relocs,
    })
}

// ---------------------------------------------------------------------------
// Minimal `/sys/kernel/btf/vmlinux` parser
// ---------------------------------------------------------------------------

struct BtfTypeEntry<'a> {
    name_off: u32,
    kind: u32,
    vlen: u16,
    kflag: bool,
    size_or_type: u32,
    body: &'a [u8],
}

struct Btf<'a> {
    types: Vec<BtfTypeEntry<'a>>, // 1-indexed via `types[id - 1]`
    strings: &'a [u8],
}

impl<'a> Btf<'a> {
    fn parse(data: &'a [u8]) -> Result<Self> {
        if data.len() < 24 {
            bail!("kernel BTF is truncated ({} bytes)", data.len());
        }
        let magic = read_u16(data, 0)?;
        if magic != BTF_MAGIC {
            bail!("unsupported kernel BTF magic 0x{magic:04x} (expected 0x{BTF_MAGIC:04x})");
        }
        let version = data[2];
        if version != 1 {
            bail!("unsupported kernel BTF version {version}");
        }
        let hdr_len = read_u32(data, 4)? as usize;
        let type_off = read_u32(data, 8)? as usize;
        let type_len = read_u32(data, 12)? as usize;
        let str_off = read_u32(data, 16)? as usize;
        let str_len = read_u32(data, 20)? as usize;

        let type_start = hdr_len
            .checked_add(type_off)
            .context("BTF type_off overflow")?;
        let type_end = type_start
            .checked_add(type_len)
            .context("BTF type_len overflow")?;
        let str_start = hdr_len
            .checked_add(str_off)
            .context("BTF str_off overflow")?;
        let str_end = str_start
            .checked_add(str_len)
            .context("BTF str_len overflow")?;
        if type_end > data.len() || str_end > data.len() {
            bail!("kernel BTF section extends past end of file");
        }

        let strings = &data[str_start..str_end];
        let mut cursor = type_start;
        let mut types = Vec::new();
        while cursor < type_end {
            if cursor + 12 > type_end {
                bail!("truncated BTF type header at offset {cursor}");
            }
            let name_off = read_u32(data, cursor)?;
            let info = read_u32(data, cursor + 4)?;
            let size_or_type = read_u32(data, cursor + 8)?;
            let vlen = (info & 0xffff) as u16;
            let kind = (info >> 24) & 0x1f;
            let kflag = (info >> 31) != 0;
            let body_start = cursor + 12;
            let body_len = btf_body_len(kind, vlen)?;
            let body_end = body_start
                .checked_add(body_len)
                .context("BTF body overflow")?;
            if body_end > type_end {
                bail!("truncated BTF type body (kind={kind}, vlen={vlen})");
            }
            types.push(BtfTypeEntry {
                name_off,
                kind,
                vlen,
                kflag,
                size_or_type,
                body: &data[body_start..body_end],
            });
            cursor = body_end;
        }
        Ok(Self { types, strings })
    }

    fn get(&self, id: u32) -> Option<&BtfTypeEntry<'a>> {
        id.checked_sub(1)
            .and_then(|idx| self.types.get(idx as usize))
    }

    fn name(&self, name_off: u32) -> Result<&'a str> {
        cstr_at(self.strings, name_off as usize)
    }

    fn find_kind_by_name(
        &self,
        kind: u32,
        wanted: &str,
    ) -> Result<Option<(u32, &BtfTypeEntry<'a>)>> {
        for (idx, entry) in self.types.iter().enumerate() {
            if entry.kind == kind && self.name(entry.name_off)? == wanted {
                return Ok(Some(((idx + 1) as u32, entry)));
            }
        }
        Ok(None)
    }

    fn struct_field_offset(&self, struct_name: &str, field_name: &str) -> Result<Option<u32>> {
        let Some((id, _)) = self.find_kind_by_name(BTF_KIND_STRUCT, struct_name)? else {
            return Ok(None);
        };
        self.find_member_offset(id, field_name, 0, 0)
    }

    fn find_member_offset(
        &self,
        type_id: u32,
        field_name: &str,
        base_bytes: u32,
        depth: u32,
    ) -> Result<Option<u32>> {
        if depth > 6 {
            return Ok(None);
        }
        let Some(entry) = self.get(type_id) else {
            return Ok(None);
        };
        if entry.kind != BTF_KIND_STRUCT && entry.kind != BTF_KIND_UNION {
            return Ok(None);
        }
        for member in entry.body.chunks_exact(12) {
            let m_name_off = read_u32(member, 0)?;
            let m_type = read_u32(member, 4)?;
            let raw_off = read_u32(member, 8)?;
            let bit_off = if entry.kflag {
                raw_off & 0x00ff_ffff
            } else {
                raw_off
            };
            let byte_off = base_bytes + (bit_off / 8);
            let m_name = self.name(m_name_off)?;
            if m_name == field_name {
                return Ok(Some(byte_off));
            }
            if m_name.is_empty() {
                if let Some(found) =
                    self.find_member_offset(m_type, field_name, byte_off, depth + 1)?
                {
                    return Ok(Some(found));
                }
            }
        }
        Ok(None)
    }

    fn enum_value(&self, enum_name: &str, variant: &str) -> Result<Option<u32>> {
        if let Some((_, entry)) = self.find_kind_by_name(BTF_KIND_ENUM, enum_name)? {
            for item in entry.body.chunks_exact(8) {
                let name_off = read_u32(item, 0)?;
                let val = read_u32(item, 4)?;
                if self.name(name_off)? == variant {
                    return Ok(Some(val));
                }
            }
        }
        if let Some((_, entry)) = self.find_kind_by_name(BTF_KIND_ENUM64, enum_name)? {
            for item in entry.body.chunks_exact(12) {
                let name_off = read_u32(item, 0)?;
                let val_lo = read_u32(item, 4)?;
                if self.name(name_off)? == variant {
                    return Ok(Some(val_lo));
                }
            }
        }
        Ok(None)
    }
}

fn btf_body_len(kind: u32, vlen: u16) -> Result<usize> {
    let n = vlen as usize;
    Ok(match kind {
        BTF_KIND_INT | BTF_KIND_VAR | BTF_KIND_DECL_TAG => 4,
        BTF_KIND_ARRAY => 12,
        BTF_KIND_STRUCT | BTF_KIND_UNION | BTF_KIND_DATASEC | BTF_KIND_ENUM64 => n * 12,
        BTF_KIND_ENUM | BTF_KIND_FUNC_PROTO => n * 8,
        // PTR, FWD, TYPEDEF, VOLATILE, CONST, RESTRICT, FUNC, FLOAT, TYPE_TAG, UNKN
        0 | 2 | 7 | 8 | 9 | 10 | 11 | 12 | 16 | 18 => 0,
        other => bail!("unrecognized BTF type kind {other}"),
    })
}

fn resolve_kernel_layout(btf_bytes: &[u8]) -> Result<KernelLayout> {
    let btf = Btf::parse(btf_bytes)?;

    let (attach_btf_id, func_entry) = btf
        .find_kind_by_name(BTF_KIND_FUNC, TARGET_SYMBOL)?
        .ok_or_else(|| {
            anyhow!(
                "kernel BTF does not export `{TARGET_SYMBOL}`; `cix refusals` cannot observe SocketBindDeny refusals on this kernel"
            )
        })?;

    let proto = btf
        .get(func_entry.size_or_type)
        .filter(|e| e.kind == BTF_KIND_FUNC_PROTO)
        .ok_or_else(|| anyhow!("kernel BTF has invalid prototype for `{TARGET_SYMBOL}`"))?;

    let mut param_names = Vec::with_capacity(proto.vlen as usize);
    for param in proto.body.chunks_exact(8) {
        let name_off = read_u32(param, 0)?;
        param_names.push(btf.name(name_off)?);
    }
    if param_names.len() != 6
        || param_names[0] != "sk"
        || param_names[1] != "uaddr"
        || param_names[3] != "atype"
    {
        bail!(
            "unsupported kernel signature for `{TARGET_SYMBOL}`: expected 6 parameters (sk, uaddr, _, atype, _, _), found ({})",
            param_names.join(", ")
        );
    }

    let cgroup_inet4_bind = btf
        .enum_value("cgroup_bpf_attach_type", "CGROUP_INET4_BIND")?
        .ok_or_else(|| anyhow!("kernel BTF is missing CGROUP_INET4_BIND"))?;
    let cgroup_inet6_bind = btf
        .enum_value("cgroup_bpf_attach_type", "CGROUP_INET6_BIND")?
        .ok_or_else(|| anyhow!("kernel BTF is missing CGROUP_INET6_BIND"))?;

    let off_sk_protocol = btf
        .struct_field_offset("sock", "sk_protocol")?
        .ok_or_else(|| anyhow!("kernel BTF is missing sock.sk_protocol"))?;
    let off_sk_cgrp_data = btf
        .struct_field_offset("sock", "sk_cgrp_data")?
        .ok_or_else(|| anyhow!("kernel BTF is missing sock.sk_cgrp_data"))?;
    let off_cgrp_data_cgroup = btf
        .struct_field_offset("sock_cgroup_data", "cgroup")?
        .ok_or_else(|| anyhow!("kernel BTF is missing sock_cgroup_data.cgroup"))?;
    let off_cgrp_kn = btf
        .struct_field_offset("cgroup", "kn")?
        .ok_or_else(|| anyhow!("kernel BTF is missing cgroup.kn"))?;
    let off_kn_name = btf
        .struct_field_offset("kernfs_node", "name")?
        .ok_or_else(|| anyhow!("kernel BTF is missing kernfs_node.name"))?;
    let off_kn_parent = match btf.struct_field_offset("kernfs_node", "__parent")? {
        Some(off) => off,
        None => btf
            .struct_field_offset("kernfs_node", "parent")?
            .ok_or_else(|| anyhow!("kernel BTF is missing kernfs_node.__parent / parent"))?,
    };
    let off_sin_port = btf
        .struct_field_offset("sockaddr_in", "sin_port")?
        .unwrap_or(2);
    let off_sin6_port = btf
        .struct_field_offset("sockaddr_in6", "sin6_port")?
        .unwrap_or(2);

    Ok(KernelLayout {
        attach_btf_id,
        config: RefusalConfig {
            cgroup_inet4_bind,
            cgroup_inet6_bind,
            off_sk_protocol,
            off_sk_cgrp: off_sk_cgrp_data + off_cgrp_data_cgroup,
            off_cgrp_kn,
            off_kn_name,
            off_kn_parent,
            off_sin_port,
            off_sin6_port,
            reserved: 0,
        },
    })
}

// ---------------------------------------------------------------------------
// Raw `bpf(2)` syscall wrappers & kernel-shared ring buffer consumer
// ---------------------------------------------------------------------------

fn sys_bpf(cmd: libc::c_long, attr: &[u8]) -> io::Result<libc::c_long> {
    let rc = unsafe { libc::syscall(libc::SYS_bpf, cmd, attr.as_ptr(), attr.len() as u32) };
    if rc < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(rc)
    }
}

fn bpf_map_create(
    map_type: u32,
    key_size: u32,
    value_size: u32,
    max_entries: u32,
) -> Result<OwnedFd> {
    let mut attr = [0u8; 72];
    write_u32(&mut attr, 0, map_type);
    write_u32(&mut attr, 4, key_size);
    write_u32(&mut attr, 8, value_size);
    write_u32(&mut attr, 12, max_entries);
    let fd = sys_bpf(BPF_MAP_CREATE, &attr)? as RawFd;
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

fn bpf_map_update_config(map_fd: RawFd, cfg: &RefusalConfig) -> Result<()> {
    let key: u32 = 0;
    let mut attr = [0u8; 32];
    write_u32(&mut attr, 0, map_fd as u32);
    write_u64(&mut attr, 8, &key as *const u32 as u64);
    write_u64(&mut attr, 16, cfg as *const RefusalConfig as u64);
    write_u64(&mut attr, 24, 0); // BPF_ANY
    sys_bpf(BPF_MAP_UPDATE_ELEM, &attr)?;
    Ok(())
}

fn bpf_prog_load_fexit(insns: &[u8], attach_btf_id: u32) -> Result<OwnedFd> {
    let license = b"GPL\0";
    let prog_name = b"cix_refusals\0\0\0\0";

    // First try without verifier log overhead; on error, retry with a large log buffer for diagnostics.
    let try_load = |log_buf: Option<&mut [u8]>| -> io::Result<OwnedFd> {
        // Offsets match `union bpf_attr` prog_load fields in Linux UAPI `linux/bpf.h`.
        let mut attr = [0u8; 160];
        write_u32(&mut attr, 0, BPF_PROG_TYPE_TRACING);
        write_u32(&mut attr, 4, (insns.len() / 8) as u32);
        write_u64(&mut attr, 8, insns.as_ptr() as u64);
        write_u64(&mut attr, 16, license.as_ptr() as u64);
        if let Some(buf) = log_buf {
            write_u32(&mut attr, 24, 1); // log_level
            write_u32(&mut attr, 28, buf.len() as u32);
            write_u64(&mut attr, 32, buf.as_mut_ptr() as u64);
        }
        attr[48..64].copy_from_slice(prog_name);
        write_u32(&mut attr, 68, BPF_TRACE_FEXIT);
        write_u32(&mut attr, 108, attach_btf_id);
        let fd = sys_bpf(BPF_PROG_LOAD, &attr)? as RawFd;
        Ok(unsafe { OwnedFd::from_raw_fd(fd) })
    };

    match try_load(None) {
        Ok(fd) => Ok(fd),
        Err(err) => {
            let mut log_buf = vec![0u8; 256 * 1024];
            let _ = try_load(Some(&mut log_buf));
            let log = CStr::from_bytes_until_nul(&log_buf)
                .ok()
                .and_then(|c| c.to_str().ok())
                .unwrap_or("")
                .trim();
            if log.is_empty() {
                Err(err.into())
            } else {
                bail!("BPF verifier rejected program ({err}):\n{log}")
            }
        }
    }
}

fn bpf_link_create_fexit(prog_fd: RawFd) -> Result<OwnedFd> {
    let mut attr = [0u8; 64];
    write_u32(&mut attr, 0, prog_fd as u32);
    write_u32(&mut attr, 4, 0);
    write_u32(&mut attr, 8, BPF_TRACE_FEXIT);
    let fd = sys_bpf(BPF_LINK_CREATE, &attr)? as RawFd;
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

fn create_epoll_for_fd(fd: RawFd) -> Result<OwnedFd> {
    let epoll_raw = unsafe { libc::epoll_create1(libc::EPOLL_CLOEXEC) };
    if epoll_raw < 0 {
        return Err(io::Error::last_os_error()).context("creating epoll instance");
    }
    let epoll_fd = unsafe { OwnedFd::from_raw_fd(epoll_raw) };
    let mut ev = libc::epoll_event {
        events: libc::EPOLLIN as u32,
        u64: fd as u64,
    };
    if unsafe { libc::epoll_ctl(epoll_fd.as_raw_fd(), libc::EPOLL_CTL_ADD, fd, &mut ev) } < 0 {
        return Err(io::Error::last_os_error()).context("registering ring buffer with epoll");
    }
    Ok(epoll_fd)
}

struct RingBuffer {
    consumer_map: *mut libc::c_void,
    producer_map: *mut libc::c_void,
    page_size: usize,
    ring_size: usize,
}

impl RingBuffer {
    fn new(map_fd: RawFd, ring_size: usize) -> Result<Self> {
        let page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as usize;
        if page_size == 0 || !ring_size.is_multiple_of(page_size) || !ring_size.is_power_of_two() {
            bail!("invalid ring buffer geometry (page_size={page_size}, ring_size={ring_size})");
        }
        let consumer_map = unsafe {
            libc::mmap(
                ptr::null_mut(),
                page_size,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                map_fd,
                0,
            )
        };
        if consumer_map == libc::MAP_FAILED {
            return Err(io::Error::last_os_error())
                .context("mmapping BPF ring buffer consumer page");
        }
        let producer_len = page_size + 2 * ring_size;
        let producer_map = unsafe {
            libc::mmap(
                ptr::null_mut(),
                producer_len,
                libc::PROT_READ,
                libc::MAP_SHARED,
                map_fd,
                page_size as libc::off_t,
            )
        };
        if producer_map == libc::MAP_FAILED {
            let err = io::Error::last_os_error();
            unsafe {
                libc::munmap(consumer_map, page_size);
            }
            return Err(err).context("mmapping BPF ring buffer producer/data pages");
        }
        Ok(Self {
            consumer_map,
            producer_map,
            page_size,
            ring_size,
        })
    }

    fn drain(&self, mut on_event: impl FnMut(&RawRefusalEvent)) {
        // Atomics here synchronize with the Linux kernel's BPF ring buffer ABI
        // across the shared mmap consumer/producer pages.
        let cons_atomic = unsafe { &*(self.consumer_map as *const AtomicU64) };
        let prod_atomic = unsafe { &*(self.producer_map as *const AtomicU64) };
        let data_base = unsafe { (self.producer_map as *const u8).add(self.page_size) };
        let mask = (self.ring_size - 1) as u64;

        let mut cons_pos = cons_atomic.load(Ordering::Relaxed);
        let prod_pos = prod_atomic.load(Ordering::Acquire);

        while cons_pos < prod_pos {
            let offset = (cons_pos & mask) as usize;
            let hdr_ptr = unsafe { data_base.add(offset) };
            let len_word = unsafe { &*(hdr_ptr as *const AtomicU32) }.load(Ordering::Acquire);
            if (len_word & BPF_RINGBUF_BUSY_BIT) != 0 {
                break;
            }
            let discarded = (len_word & BPF_RINGBUF_DISCARD_BIT) != 0;
            let payload_len =
                (len_word & !(BPF_RINGBUF_BUSY_BIT | BPF_RINGBUF_DISCARD_BIT)) as usize;
            let step = ((payload_len + 8 + 7) & !7) as u64;

            if !discarded && payload_len >= size_of::<RawRefusalEvent>() {
                let raw = unsafe { ptr::read_unaligned(hdr_ptr.add(8) as *const RawRefusalEvent) };
                on_event(&raw);
            }

            cons_pos = cons_pos.wrapping_add(step);
            cons_atomic.store(cons_pos, Ordering::Release);
        }
    }
}

impl Drop for RingBuffer {
    fn drop(&mut self) {
        unsafe {
            libc::munmap(self.producer_map, self.page_size + 2 * self.ring_size);
            libc::munmap(self.consumer_map, self.page_size);
        }
    }
}

// ---------------------------------------------------------------------------
// Small binary helpers
// ---------------------------------------------------------------------------

fn read_u16(buf: &[u8], off: usize) -> Result<u16> {
    let bytes: [u8; 2] = buf
        .get(off..off + 2)
        .with_context(|| format!("truncated u16 at offset {off}"))?
        .try_into()
        .unwrap();
    Ok(u16::from_le_bytes(bytes))
}

fn read_u32(buf: &[u8], off: usize) -> Result<u32> {
    let bytes: [u8; 4] = buf
        .get(off..off + 4)
        .with_context(|| format!("truncated u32 at offset {off}"))?
        .try_into()
        .unwrap();
    Ok(u32::from_le_bytes(bytes))
}

fn read_u64(buf: &[u8], off: usize) -> Result<u64> {
    let bytes: [u8; 8] = buf
        .get(off..off + 8)
        .with_context(|| format!("truncated u64 at offset {off}"))?
        .try_into()
        .unwrap();
    Ok(u64::from_le_bytes(bytes))
}

fn write_u32(buf: &mut [u8], off: usize, val: u32) {
    buf[off..off + 4].copy_from_slice(&val.to_le_bytes());
}

fn write_u64(buf: &mut [u8], off: usize, val: u64) {
    buf[off..off + 8].copy_from_slice(&val.to_le_bytes());
}

fn cstr_at(table: &[u8], off: usize) -> Result<&str> {
    let slice = table
        .get(off..)
        .with_context(|| format!("string offset {off} out of bounds"))?;
    let cstr = CStr::from_bytes_until_nul(slice).context("unterminated string in binary table")?;
    cstr.to_str().context("non-UTF-8 string in binary table")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build_synthetic_btf(include_symbol: bool, use_old_parent: bool) -> Vec<u8> {
        let mut strings = vec![0u8];
        let mut add_str = |s: &str| -> u32 {
            let off = strings.len() as u32;
            strings.extend_from_slice(s.as_bytes());
            strings.push(0);
            off
        };

        let mut types = Vec::new();
        let push_hdr =
            |buf: &mut Vec<u8>, name_off: u32, kind: u32, vlen: u16, size_or_type: u32| {
                let info = (kind << 24) | (vlen as u32);
                buf.extend_from_slice(&name_off.to_le_bytes());
                buf.extend_from_slice(&info.to_le_bytes());
                buf.extend_from_slice(&size_or_type.to_le_bytes());
            };

        // 1: enum cgroup_bpf_attach_type
        let enum_name = add_str("cgroup_bpf_attach_type");
        let inet4 = add_str("CGROUP_INET4_BIND");
        let inet6 = add_str("CGROUP_INET6_BIND");
        push_hdr(&mut types, enum_name, BTF_KIND_ENUM, 2, 4);
        types.extend_from_slice(&inet4.to_le_bytes());
        types.extend_from_slice(&5u32.to_le_bytes());
        types.extend_from_slice(&inet6.to_le_bytes());
        types.extend_from_slice(&6u32.to_le_bytes());

        // 2: struct sock_cgroup_data { cgroup @ 8 }
        let scd_name = add_str("sock_cgroup_data");
        let f_cgroup = add_str("cgroup");
        push_hdr(&mut types, scd_name, BTF_KIND_STRUCT, 1, 16);
        types.extend_from_slice(&f_cgroup.to_le_bytes());
        types.extend_from_slice(&0u32.to_le_bytes());
        types.extend_from_slice(&(8u32 * 8).to_le_bytes());

        // 3: struct sock { sk_protocol @ 12, sk_cgrp_data @ 64 }
        let sock_name = add_str("sock");
        let f_proto = add_str("sk_protocol");
        let f_cgrp_data = add_str("sk_cgrp_data");
        push_hdr(&mut types, sock_name, BTF_KIND_STRUCT, 2, 96);
        types.extend_from_slice(&f_proto.to_le_bytes());
        types.extend_from_slice(&0u32.to_le_bytes());
        types.extend_from_slice(&(12u32 * 8).to_le_bytes());
        types.extend_from_slice(&f_cgrp_data.to_le_bytes());
        types.extend_from_slice(&2u32.to_le_bytes());
        types.extend_from_slice(&(64u32 * 8).to_le_bytes());

        // 4: struct cgroup { kn @ 48 }
        let cgrp_name = add_str("cgroup");
        let f_kn = add_str("kn");
        push_hdr(&mut types, cgrp_name, BTF_KIND_STRUCT, 1, 64);
        types.extend_from_slice(&f_kn.to_le_bytes());
        types.extend_from_slice(&0u32.to_le_bytes());
        types.extend_from_slice(&(48u32 * 8).to_le_bytes());

        // 5: struct kernfs_node { parent/__parent @ 8, name @ 16 }
        let kn_name = add_str("kernfs_node");
        let f_parent = add_str(if use_old_parent { "parent" } else { "__parent" });
        let f_name = add_str("name");
        push_hdr(&mut types, kn_name, BTF_KIND_STRUCT, 2, 32);
        types.extend_from_slice(&f_parent.to_le_bytes());
        types.extend_from_slice(&0u32.to_le_bytes());
        types.extend_from_slice(&(8u32 * 8).to_le_bytes());
        types.extend_from_slice(&f_name.to_le_bytes());
        types.extend_from_slice(&0u32.to_le_bytes());
        types.extend_from_slice(&(16u32 * 8).to_le_bytes());

        // 6: FUNC_PROTO(sk, uaddr, uaddrlen, atype, t_ctx, flags)
        let p_sk = add_str("sk");
        let p_uaddr = add_str("uaddr");
        let p_uaddrlen = add_str("uaddrlen");
        let p_atype = add_str("atype");
        let p_tctx = add_str("t_ctx");
        let p_flags = add_str("flags");
        push_hdr(&mut types, 0, BTF_KIND_FUNC_PROTO, 6, 0);
        for p in [p_sk, p_uaddr, p_uaddrlen, p_atype, p_tctx, p_flags] {
            types.extend_from_slice(&p.to_le_bytes());
            types.extend_from_slice(&0u32.to_le_bytes());
        }

        // 7: FUNC __cgroup_bpf_run_filter_sock_addr -> proto 6
        if include_symbol {
            let fn_name = add_str(TARGET_SYMBOL);
            push_hdr(&mut types, fn_name, BTF_KIND_FUNC, 0, 6);
        }

        let mut out = Vec::with_capacity(24 + types.len() + strings.len());
        out.extend_from_slice(&BTF_MAGIC.to_le_bytes());
        out.push(1); // version
        out.push(0); // flags
        out.extend_from_slice(&24u32.to_le_bytes()); // hdr_len
        out.extend_from_slice(&0u32.to_le_bytes()); // type_off
        out.extend_from_slice(&(types.len() as u32).to_le_bytes());
        out.extend_from_slice(&(types.len() as u32).to_le_bytes()); // str_off
        out.extend_from_slice(&(strings.len() as u32).to_le_bytes());
        out.extend_from_slice(&types);
        out.extend_from_slice(&strings);
        out
    }

    #[test]
    fn missing_btf_reports_clear_error() {
        let err = load_vmlinux_btf(Path::new("/nonexistent/btf/vmlinux")).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("kernel BTF is unavailable"), "got: {msg}");
        assert!(msg.contains("CONFIG_DEBUG_INFO_BTF"), "got: {msg}");
    }

    #[test]
    fn missing_symbol_reports_clear_error() {
        let btf = build_synthetic_btf(false, false);
        let err = resolve_kernel_layout(&btf).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains(TARGET_SYMBOL), "got: {msg}");
    }

    #[test]
    fn resolves_layout_for_both_kernfs_parent_names() {
        for old_parent in [false, true] {
            let btf = build_synthetic_btf(true, old_parent);
            let layout = resolve_kernel_layout(&btf).expect("layout resolves");
            assert_eq!(layout.attach_btf_id, 7);
            assert_eq!(
                layout.config,
                RefusalConfig {
                    cgroup_inet4_bind: 5,
                    cgroup_inet6_bind: 6,
                    off_sk_protocol: 12,
                    off_sk_cgrp: 72,
                    off_cgrp_kn: 48,
                    off_kn_name: 16,
                    off_kn_parent: 8,
                    off_sin_port: 2,
                    off_sin6_port: 2,
                    reserved: 0,
                }
            );
        }
    }

    #[test]
    fn parses_running_kernel_btf_when_present() {
        let path = Path::new(DEFAULT_BTF_PATH);
        if !path.is_file() {
            return;
        }
        let bytes = load_vmlinux_btf(path).expect("read vmlinux BTF");
        let layout = resolve_kernel_layout(&bytes).expect("resolve running kernel layout");
        assert!(layout.attach_btf_id > 0);
        assert_eq!(layout.config.off_sin_port, 2);
        assert_eq!(layout.config.off_sin6_port, 2);
    }

    #[test]
    fn unit_filter_and_formatting_cover_tcp_udp_and_port_zero() {
        assert!(matches_unit_filter("cix-app-web.service", None));
        assert!(matches_unit_filter(
            "cix-app-web.service",
            Some("cix-app-web.service")
        ));
        assert!(matches_unit_filter(
            "cix-app-web.service",
            Some("cix-app-web")
        ));
        assert!(!matches_unit_filter(
            "cix-app-api.service",
            Some("cix-app-web")
        ));

        let ev = RefusalEvent {
            pid: 4242,
            family: 2,
            protocol: 17,
            port: 0,
            unit: "cix-app-web.service".into(),
        };
        assert_eq!(
            format_event(&ev),
            "cix-app-web.service udp 0 (ipv4, pid 4242)"
        );
    }
}
