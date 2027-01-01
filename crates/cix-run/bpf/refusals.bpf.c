// Observe binds refused by cgroup BPF programs (normally systemd SocketBindDeny=)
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

#define SEC(name) __attribute__((section(name), used))
#define CORE __attribute__((preserve_access_index))
#define UNIT_LEN 256
#define EPERM 1

#define __uint(name, val) int (*name)[val]
#define __type(name, val) typeof(val) *name

// Minimal kernel types relocated by CO-RE against the running kernel's BTF.
struct kernfs_node {
    const char *name;
    struct kernfs_node *__parent;
} CORE;
struct kernfs_node___old {
    struct kernfs_node *parent;
} CORE;
struct cgroup {
    struct kernfs_node *kn;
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

struct {
    __uint(type, 27 /* BPF_MAP_TYPE_RINGBUF */);
    __uint(max_entries, 65536);
} events SEC(".maps");

struct {
    __uint(type, 2 /* BPF_MAP_TYPE_ARRAY */);
    __uint(max_entries, 1);
    __type(key, __u32);
    __type(value, __u64);
} lost SEC(".maps");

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

    struct refusal_event *ev = bpf_ringbuf_reserve(&events, sizeof(*ev), 0);
    if (!ev) {
        __u32 zero = 0;
        __u64 *count = bpf_map_lookup_elem(&lost, &zero);
        if (count)
            __sync_fetch_and_add(count, 1);
        return 0;
    }

    struct sock *sk = (void *)ctx[0];
    struct sockaddr_in sa = {};
    bpf_probe_read_kernel(&sa, sizeof(sa), (void *)ctx[1]);

    ev->pid = (__u32)(bpf_get_current_pid_tgid() >> 32);
    ev->family = sa.sin_family;
    ev->port = __builtin_bswap16(sa.sin_port);
    ev->_pad = 0;
    CORE_READ(ev->protocol, sk->sk_protocol);

    struct cgroup *cg = 0;
    struct kernfs_node *kn = 0;
    CORE_READ(cg, sk->sk_cgrp_data.cgroup);
    if (cg)
        CORE_READ(kn, cg->kn);

    ev->unit[0] = '\0';
    // Outermost unit wins so delegated services cannot spoof another unit name.
    for (int i = 0; i < 32 && kn; i++) {
        const char *name = 0;
        char buf[UNIT_LEN];
        CORE_READ(name, kn->name);
        long n = bpf_probe_read_kernel_str(buf, sizeof(buf), name);
        if (is_unit_name(buf, n))
            bpf_probe_read_kernel_str(ev->unit, UNIT_LEN, name);

        struct kernfs_node *up = 0;
        if (__builtin_preserve_field_info(((struct kernfs_node___old *)0)->parent, 2))
            CORE_READ(up, ((struct kernfs_node___old *)kn)->parent);
        else
            CORE_READ(up, kn->__parent);
        kn = up;
    }

    bpf_ringbuf_submit(ev, 0);
    return 0;
}

char LICENSE[] SEC("license") = "GPL";
