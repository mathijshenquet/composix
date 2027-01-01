// Observe refused cgroup socket binds (systemd SocketBindDeny=) via fexit.
//
// Compiled standalone with `clang -O2 -target bpf` without kernel headers or
// vmlinux.h. At load time, `cix refusals` reads `/sys/kernel/btf/vmlinux` to
// populate the `config` map with exact struct field offsets and enum values for
// the running kernel, then patches map-fd relocations and attaches this program
// as `BPF_TRACE_FEXIT` on `__cgroup_bpf_run_filter_sock_addr`.

typedef unsigned char __u8;
typedef unsigned short __u16;
typedef unsigned int __u32;
typedef int __s32;
typedef unsigned long long __u64;

#define SEC(name) __attribute__((section(name), used))
#define EPERM 1
#define UNIT_LEN 128

// Minimal map descriptors (only symbol names are used by the ELF relocator).
struct bpf_map_def {
    __u32 type;
    __u32 key_size;
    __u32 value_size;
    __u32 max_entries;
    __u32 map_flags;
};

struct bpf_map_def SEC("maps") config = { 2 /* BPF_MAP_TYPE_ARRAY */, 4, 40, 1, 0 };
struct bpf_map_def SEC("maps") events = { 27 /* BPF_MAP_TYPE_RINGBUF */, 0, 0, 16384, 0 };

// Runtime kernel layout populated from `/sys/kernel/btf/vmlinux`.
struct refusal_config {
    __u32 cgroup_inet4_bind;
    __u32 cgroup_inet6_bind;
    __u32 off_sk_protocol;
    __u32 off_sk_cgrp;
    __u32 off_cgrp_kn;
    __u32 off_kn_name;
    __u32 off_kn_parent;
    __u32 off_sin_port;
    __u32 off_sin6_port;
    __u32 _reserved;
};

// Event written into the ring buffer for each refused bind.
struct refusal_event {
    __u32 pid;
    __u16 family;
    __u16 protocol;
    __u16 port;
    __u16 _pad;
    char unit[UNIT_LEN];
};

static void *(*bpf_map_lookup_elem)(void *map, const void *key) = (void *)1;
static __u64 (*bpf_get_current_pid_tgid)(void) = (void *)14;
static long (*bpf_probe_read_kernel)(void *dst, __u32 size, const void *unsafe_ptr) = (void *)113;
static long (*bpf_probe_read_kernel_str)(void *dst, __u32 size, const void *unsafe_ptr) = (void *)115;
static void *(*bpf_ringbuf_reserve)(void *ringbuf, __u64 size, __u64 flags) = (void *)131;
static void (*bpf_ringbuf_submit)(void *data, __u64 flags) = (void *)132;

static inline __attribute__((always_inline)) __u16 bswap16(__u16 value) {
    return (__u16)((value >> 8) | (value << 8));
}

static inline __attribute__((always_inline)) int has_unit_suffix(const char *buf, long len) {
    // Match ".service" (8 chars) or ".scope" (6 chars); `len` includes trailing NUL.
    if (len >= 9) {
        long i = len - 9;
        if (i >= 0 && i <= UNIT_LEN - 9 &&
            buf[i] == '.' && buf[i + 1] == 's' && buf[i + 2] == 'e' &&
            buf[i + 3] == 'r' && buf[i + 4] == 'v' && buf[i + 5] == 'i' &&
            buf[i + 6] == 'c' && buf[i + 7] == 'e')
            return 1;
    }
    if (len >= 7) {
        long i = len - 7;
        if (i >= 0 && i <= UNIT_LEN - 7 &&
            buf[i] == '.' && buf[i + 1] == 's' && buf[i + 2] == 'c' &&
            buf[i + 3] == 'o' && buf[i + 4] == 'p' && buf[i + 5] == 'e')
            return 1;
    }
    return 0;
}

SEC("fexit/__cgroup_bpf_run_filter_sock_addr")
int on_sock_addr(__u64 *ctx) {
    // Signature verified against BTF before load:
    // (sk [0], uaddr [1], uaddrlen [2], atype [3], t_ctx [4], flags [5]) -> ret [6].
    __s32 ret = (__s32)ctx[6];
    if (ret != -EPERM)
        return 0;

    __u32 key = 0;
    struct refusal_config *cfg = bpf_map_lookup_elem(&config, &key);
    if (!cfg)
        return 0;

    __u32 atype = (__u32)ctx[3];
    if (atype != cfg->cgroup_inet4_bind && atype != cfg->cgroup_inet6_bind)
        return 0;

    struct refusal_event *ev = bpf_ringbuf_reserve(&events, sizeof(*ev), 0);
    if (!ev)
        return 0;

    ev->pid = (__u32)(bpf_get_current_pid_tgid() >> 32);
    ev->_pad = 0;

    const char *sk = (const char *)ctx[0];
    const char *uaddr = (const char *)ctx[1];

    __u16 protocol = 0;
    bpf_probe_read_kernel(&protocol, sizeof(protocol), sk + cfg->off_sk_protocol);
    ev->protocol = protocol;

    __u16 family = 0;
    __u16 be_port = 0;
    bpf_probe_read_kernel(&family, sizeof(family), uaddr);
    __u32 port_off = (atype == cfg->cgroup_inet4_bind) ? cfg->off_sin_port : cfg->off_sin6_port;
    bpf_probe_read_kernel(&be_port, sizeof(be_port), uaddr + port_off);
    ev->family = family;
    ev->port = bswap16(be_port);

    // Resolve the systemd unit from the socket's cgroup kernfs_node, walking up to
    // four parents to handle units with delegated subcgroups.
    const char *cgrp = 0;
    bpf_probe_read_kernel(&cgrp, sizeof(cgrp), sk + cfg->off_sk_cgrp);
    const char *kn = 0;
    if (cgrp)
        bpf_probe_read_kernel(&kn, sizeof(kn), cgrp + cfg->off_cgrp_kn);

    ev->unit[0] = '\0';
    #pragma unroll
    for (int depth = 0; depth < 4; depth++) {
        if (!kn)
            break;
        const char *name_ptr = 0;
        bpf_probe_read_kernel(&name_ptr, sizeof(name_ptr), kn + cfg->off_kn_name);
        if (name_ptr) {
            char buf[UNIT_LEN];
            __builtin_memset(buf, 0, sizeof(buf));
            long n = bpf_probe_read_kernel_str(buf, sizeof(buf), name_ptr);
            if (depth == 0 && n > 0)
                __builtin_memcpy(ev->unit, buf, UNIT_LEN);
            if (n > 0 && has_unit_suffix(buf, n)) {
                __builtin_memcpy(ev->unit, buf, UNIT_LEN);
                break;
            }
        }
        const char *parent = 0;
        bpf_probe_read_kernel(&parent, sizeof(parent), kn + cfg->off_kn_parent);
        kn = parent;
    }

    bpf_ringbuf_submit(ev, 0);
    return 0;
}

char LICENSE[] SEC("license") = "GPL";
