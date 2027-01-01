// Observe refused cgroup socket binds (systemd SocketBindDeny=) via fexit.
// Fires only on __cgroup_bpf_run_filter_sock_addr returning -EPERM for bind4/bind6.
#include "vmlinux.h"
#include <bpf/bpf_core_read.h>
#include <bpf/bpf_endian.h>
#include <bpf/bpf_helpers.h>
#include <bpf/bpf_tracing.h>

#define EPERM 1

struct refusal_event {
    __u32 pid;
    __u16 family;
    __u16 protocol;
    __u16 port;
    char unit[128];
};

struct {
    __uint(type, BPF_MAP_TYPE_RINGBUF);
    __uint(max_entries, 16384);
} events SEC(".maps");

static __always_inline bool has_unit_suffix(const char *s, long n) {
    // Match ".service" (8) or ".scope" (6) at end of string (n includes NUL).
    if (n >= 9) {
        long i = n - 9;
        if (i >= 0 && i <= 119 &&
            s[i] == '.' && s[i + 1] == 's' && s[i + 2] == 'e' &&
            s[i + 3] == 'r' && s[i + 4] == 'v' && s[i + 5] == 'i' &&
            s[i + 6] == 'c' && s[i + 7] == 'e')
            return true;
    }
    if (n >= 7) {
        long i = n - 7;
        if (i >= 0 && i <= 121 &&
            s[i] == '.' && s[i + 1] == 's' && s[i + 2] == 'c' &&
            s[i + 3] == 'o' && s[i + 4] == 'p' && s[i + 5] == 'e')
            return true;
    }
    return false;
}

SEC("fexit/__cgroup_bpf_run_filter_sock_addr")
int BPF_PROG(on_sock_addr,
             struct sock *sk,
             struct sockaddr *uaddr,
             int *uaddrlen,
             enum cgroup_bpf_attach_type atype,
             void *t_ctx,
             __u32 *flags,
             int ret)
{
    if (ret != -EPERM)
        return 0;
    if (atype != CGROUP_INET4_BIND && atype != CGROUP_INET6_BIND)
        return 0;

    struct refusal_event *ev = bpf_ringbuf_reserve(&events, sizeof(*ev), 0);
    if (!ev)
        return 0;

    ev->pid = bpf_get_current_pid_tgid() >> 32;
    ev->protocol = BPF_CORE_READ(sk, sk_protocol);

    if (atype == CGROUP_INET4_BIND) {
        struct sockaddr_in sin = {};
        bpf_core_read(&sin, sizeof(sin), uaddr);
        ev->family = sin.sin_family;
        ev->port = bpf_ntohs(sin.sin_port);
    } else {
        struct sockaddr_in6 sin6 = {};
        bpf_core_read(&sin6, sizeof(sin6), uaddr);
        ev->family = sin6.sin6_family;
        ev->port = bpf_ntohs(sin6.sin6_port);
    }

    // Resolve the systemd unit directly from the socket's cgroup kernfs_node.
    // Walk up to 4 parents to handle services with delegated subcgroups.
    struct kernfs_node *kn = BPF_CORE_READ(sk, sk_cgrp_data.cgroup, kn);
    ev->unit[0] = '\0';
    #pragma unroll
    for (int depth = 0; depth < 4; depth++) {
        if (!kn)
            break;
        const char *name = BPF_CORE_READ(kn, name);
        char buf[128] = {};
        long n = bpf_core_read_str(buf, sizeof(buf), name);
        if (depth == 0 && n > 0)
            __builtin_memcpy(ev->unit, buf, sizeof(ev->unit));
        if (n > 0 && has_unit_suffix(buf, n)) {
            __builtin_memcpy(ev->unit, buf, sizeof(ev->unit));
            break;
        }
        kn = BPF_CORE_READ(kn, __parent);
    }

    bpf_ringbuf_submit(ev, 0);
    return 0;
}

char LICENSE[] SEC("license") = "GPL";
