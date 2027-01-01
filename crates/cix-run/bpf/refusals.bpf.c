// Observe binds refused to cix units (normally by systemd SocketBindDeny=)
// via fexit/__cgroup_bpf_run_filter_sock_addr.
//
// Compiled standalone with `clang -g -O2 -target bpf` using minimal CO-RE struct
// definitions so no kernel sources or vmlinux.h are needed at build time.
// Requires Linux 6.7+ (6-parameter __cgroup_bpf_run_filter_sock_addr) with BTF.

typedef unsigned char __u8;
typedef unsigned short __u16;
typedef unsigned int __u32;
typedef int __s32;
typedef unsigned long long __u64;
typedef long long __s64;

#define SEC(name) __attribute__((section(name), used))
#define CORE __attribute__((preserve_access_index))
#define UNIT_LEN 256
#define EPERM 1

#define __uint(name, val) int (*name)[val]
#define __type(name, val) typeof(val) *name

// Minimal kernel types relocated by CO-RE against the running kernel's BTF.
struct kernfs_node {
    const char *name;
    __u64 id;
} CORE;
struct cgroup {
    int level;
    struct kernfs_node *kn;
    struct cgroup *ancestors[];
} CORE;
struct sock_cgroup_data {
    struct cgroup *cgroup;
} CORE;
struct sock {
    __u16 sk_protocol;
    struct sock_cgroup_data sk_cgrp_data;
} CORE;
// UAPI layout; sin6_family and sin6_port sit at the same offsets.
struct sockaddr_in {
    __u16 sin_family;
    __u16 sin_port;
};
enum cgroup_bpf_attach_type {
    CGROUP_INET4_BIND = 1,
    CGROUP_INET6_BIND = 2,
};

#define WINDOW_NS 10000000000ULL
#define REPORTS_PER_WINDOW 10

struct port_key {
    __u64 unit;
    __u16 protocol;
    __u16 port;
    __u32 zero;
};
struct budget {
    __u64 start;
    __u64 used;
    __u64 skipped;
};

struct {
    __uint(type, 27 /* BPF_MAP_TYPE_RINGBUF */);
    __uint(max_entries, 65536);
} events SEC(".maps");

// Ports reported less than WINDOW_NS ago.
struct {
    __uint(type, 9 /* BPF_MAP_TYPE_LRU_HASH */);
    __uint(max_entries, 4096);
    __type(key, struct port_key);
    __type(value, __u64);
} seen SEC(".maps");

// Reports left per unit, so that one unit cannot fill the ring or the journal.
struct {
    __uint(type, 9 /* BPF_MAP_TYPE_LRU_HASH */);
    __uint(max_entries, 1024);
    __type(key, __u64);
    __type(value, struct budget);
} budgets SEC(".maps");

struct refusal_event {
    __u64 skipped;
    __u32 pid;
    __u16 family;
    __u16 protocol;
    __u16 port;
    __u16 last;
    char unit[UNIT_LEN];
};

static void *(*bpf_map_lookup_elem)(void *map, const void *key) = (void *)1;
static long (*bpf_map_update_elem)(void *map, const void *key, const void *value, __u64 flags) = (void *)2;
static __u64 (*bpf_ktime_get_ns)(void) = (void *)5;
static __u64 (*bpf_get_current_pid_tgid)(void) = (void *)14;
static long (*bpf_probe_read_kernel)(void *dst, __u32 size, const void *src) = (void *)113;
static long (*bpf_probe_read_kernel_str)(void *dst, __u32 size, const void *src) = (void *)115;
static void *(*bpf_ringbuf_reserve)(void *ringbuf, __u64 size, __u64 flags) = (void *)131;
static void (*bpf_ringbuf_submit)(void *data, __u64 flags) = (void *)132;

#define CORE_READ(dst, src) \
    bpf_probe_read_kernel(&(dst), sizeof(dst), __builtin_preserve_access_index(&(src)))

static inline __attribute__((always_inline)) int is_unit_name(const char *s, long n) {
    // `n` includes trailing NUL: match ".service" (8 chars) or ".scope" (6 chars).
    if (n > 9 && n <= UNIT_LEN) {
        __u32 at = (__u32)(n - 9) & (UNIT_LEN - 1);
        if (at <= UNIT_LEN - 9 &&
            s[at] == '.' && s[at + 1] == 's' && s[at + 2] == 'e' && s[at + 3] == 'r' &&
            s[at + 4] == 'v' && s[at + 5] == 'i' && s[at + 6] == 'c' && s[at + 7] == 'e')
            return 1;
    }
    if (n > 7 && n <= UNIT_LEN) {
        __u32 at = (__u32)(n - 7) & (UNIT_LEN - 1);
        if (at <= UNIT_LEN - 7 &&
            s[at] == '.' && s[at + 1] == 's' && s[at + 2] == 'c' &&
            s[at + 3] == 'o' && s[at + 4] == 'p' && s[at + 5] == 'e')
            return 1;
    }
    return 0;
}

// Signed: another CPU can have stored a start that is later than this CPU's `now`.
static inline __attribute__((always_inline)) int window_over(__u64 now, __u64 start) {
    return (__s64)(now - start) >= (__s64)WINDOW_NS;
}

SEC("fexit/__cgroup_bpf_run_filter_sock_addr")
int on_sock_addr(__u64 *ctx) {
    // Linux 6.7+ signature: (sk [0], uaddr [1], uaddrlen [2], atype [3], t_ctx [4], flags [5]) -> ret [6].
    if ((__s32)ctx[6] != -EPERM)
        return 0;

    __u32 atype = (__u32)ctx[3];
    __u32 inet4 = __builtin_preserve_enum_value(*(enum cgroup_bpf_attach_type *)CGROUP_INET4_BIND, 1);
    __u32 inet6 = __builtin_preserve_enum_value(*(enum cgroup_bpf_attach_type *)CGROUP_INET6_BIND, 1);
    if (atype != inet4 && atype != inet6)
        return 0;

    struct sock *sk = (void *)ctx[0];
    struct cgroup *cg = 0;
    int level = 0;
    CORE_READ(cg, sk->sk_cgrp_data.cgroup);
    if (!cg)
        return 0;
    CORE_READ(level, cg->level);
    struct cgroup **ancestors = (void *)__builtin_preserve_access_index(&cg->ancestors);

    // From the root down: the first unit is the one systemd started; names below it are the service's own.
    char unit[UNIT_LEN];
    struct kernfs_node *kn = 0;
    int found = 0;
    for (int i = 1; i < 16 && i <= level; i++) {
        struct cgroup *at = 0;
        const char *name = 0;
        bpf_probe_read_kernel(&at, sizeof(at), ancestors + i);
        if (!at)
            break;
        CORE_READ(kn, at->kn);
        if (!kn)
            break;
        CORE_READ(name, kn->name);
        if (name && is_unit_name(unit, bpf_probe_read_kernel_str(unit, sizeof(unit), name))) {
            found = 1;
            break;
        }
    }
    if (!found || unit[0] != 'c' || unit[1] != 'i' || unit[2] != 'x' || unit[3] != '-')
        return 0;

    struct sockaddr_in sa = {};
    struct port_key key = {};
    bpf_probe_read_kernel(&sa, sizeof(sa), (void *)ctx[1]);
    CORE_READ(key.unit, kn->id);
    CORE_READ(key.protocol, sk->sk_protocol);
    key.port = __builtin_bswap16(sa.sin_port);

    __u64 now = bpf_ktime_get_ns();
    struct budget *budget = bpf_map_lookup_elem(&budgets, &key.unit);
    if (!budget) {
        struct budget fresh = {.start = now};
        bpf_map_update_elem(&budgets, &key.unit, &fresh, 1 /* BPF_NOEXIST */);
        budget = bpf_map_lookup_elem(&budgets, &key.unit);
        if (!budget)
            return 0;
    }

    __u64 bstart = budget->start;
    if (window_over(now, bstart) &&
        __sync_val_compare_and_swap(&budget->start, bstart, now) == bstart)
        budget->used = 0;

    // Lockless RCU lookup first; atomically claim with BPF_NOEXIST on miss or CAS on rollover.
    int claimed = 0;
    __u64 *reported = bpf_map_lookup_elem(&seen, &key);
    if (!reported) {
        if (bpf_map_update_elem(&seen, &key, &now, 1 /* BPF_NOEXIST */) == 0)
            claimed = 1;
    } else {
        __u64 prev = *reported;
        if (window_over(now, prev) &&
            __sync_val_compare_and_swap(reported, prev, now) == prev)
            claimed = 1;
    }

    __u64 used = REPORTS_PER_WINDOW;
    if (claimed)
        used = __sync_fetch_and_add(&budget->used, 1);

    struct refusal_event *ev = 0;
    if (used < REPORTS_PER_WINDOW)
        ev = bpf_ringbuf_reserve(&events, sizeof(*ev), 0);
    if (!ev) {
        __sync_fetch_and_add(&budget->skipped, 1);
        return 0;
    }

    ev->skipped = __sync_lock_test_and_set(&budget->skipped, 0);
    ev->pid = (__u32)(bpf_get_current_pid_tgid() >> 32);
    ev->family = sa.sin_family;
    ev->protocol = key.protocol;
    ev->port = key.port;
    ev->last = used == REPORTS_PER_WINDOW - 1;
    bpf_probe_read_kernel(ev->unit, UNIT_LEN, unit);
    bpf_ringbuf_submit(ev, 0);
    return 0;
}

char LICENSE[] SEC("license") = "GPL";
