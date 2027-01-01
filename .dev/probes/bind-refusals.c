// Minimal watcher for bind-refusals.bpf.c: attaches the fexit program (unpinned,
// so kernel auto-detaches on exit) and writes refusal lines to systemd-journald
// with OBJECT_SYSTEMD_UNIT= so `journalctl -u <unit>` displays them.
#include <bpf/libbpf.h>
#include <errno.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/un.h>
#include <unistd.h>

struct refusal_event {
    uint32_t pid;
    uint16_t family;
    uint16_t protocol;
    uint16_t port;
    char unit[128];
};

static volatile sig_atomic_t stop = 0;
static int journal_fd = -1;
static const char *unit_prefix = NULL;

static void on_signal(int sig) {
    (void)sig;
    stop = 1;
}

static const char *proto_name(uint16_t proto) {
    switch (proto) {
    case 6:  return "tcp";
    case 17: return "udp";
    case 132: return "sctp";
    default: return "other";
    }
}

static const char *family_name(uint16_t fam) {
    switch (fam) {
    case 2:  return "ipv4";
    case 10: return "ipv6";
    default: return "unknown";
    }
}

static void emit_journal(const struct refusal_event *ev, const char *proto, const char *fam) {
    if (journal_fd < 0)
        return;
    char buf[1024];
    int n = snprintf(
        buf, sizeof(buf),
        "MESSAGE=refused bind: %s %s port %u (EPERM from SocketBindDeny) in %s (pid=%u)\n"
        "PRIORITY=4\n"
        "SYSLOG_IDENTIFIER=cix-bind-refusal\n"
        "OBJECT_SYSTEMD_UNIT=%s\n"
        "OBJECT_PID=%u\n"
        "CIX_BIND_PROTO=%s\n"
        "CIX_BIND_FAMILY=%s\n"
        "CIX_BIND_PORT=%u\n",
        proto, fam, ev->port, ev->unit, ev->pid,
        ev->unit, ev->pid, proto, fam, ev->port);
    if (n <= 0 || n >= (int)sizeof(buf))
        return;
    struct sockaddr_un sa = { .sun_family = AF_UNIX };
    strncpy(sa.sun_path, "/run/systemd/journal/socket", sizeof(sa.sun_path) - 1);
    (void)sendto(journal_fd, buf, (size_t)n, 0, (struct sockaddr *)&sa, sizeof(sa));
}

static int on_event(void *ctx, void *data, size_t len) {
    (void)ctx;
    if (len < sizeof(struct refusal_event))
        return 0;
    const struct refusal_event *ev = data;
    if (unit_prefix && strncmp(ev->unit, unit_prefix, strlen(unit_prefix)) != 0)
        return 0;

    const char *proto = proto_name(ev->protocol);
    const char *fam = family_name(ev->family);
    printf("refused unit=%s proto=%s family=%s port=%u pid=%u\n",
           ev->unit, proto, fam, ev->port, ev->pid);
    fflush(stdout);
    emit_journal(ev, proto, fam);
    return 0;
}

int main(int argc, char **argv) {
    if (argc < 2) {
        fprintf(stderr, "usage: %s <bind-refusals.bpf.o> [--unit-prefix <prefix>]\n", argv[0]);
        return 2;
    }
    const char *obj_path = argv[1];
    for (int i = 2; i < argc; i++) {
        if (strcmp(argv[i], "--unit-prefix") == 0 && i + 1 < argc) {
            unit_prefix = argv[++i];
        } else {
            fprintf(stderr, "unknown argument: %s\n", argv[i]);
            return 2;
        }
    }

    signal(SIGINT, on_signal);
    signal(SIGTERM, on_signal);

    journal_fd = socket(AF_UNIX, SOCK_DGRAM, 0);
    if (journal_fd < 0) {
        perror("socket(AF_UNIX)");
        return 1;
    }

    struct bpf_object *obj = bpf_object__open_file(obj_path, NULL);
    if (!obj) {
        perror("bpf_object__open_file");
        return 1;
    }
    if (bpf_object__load(obj)) {
        perror("bpf_object__load");
        bpf_object__close(obj);
        return 1;
    }

    struct bpf_program *prog = bpf_object__find_program_by_name(obj, "on_sock_addr");
    if (!prog) {
        fprintf(stderr, "program on_sock_addr not found\n");
        bpf_object__close(obj);
        return 1;
    }
    struct bpf_link *link = bpf_program__attach(prog);
    if (!link) {
        perror("bpf_program__attach");
        bpf_object__close(obj);
        return 1;
    }

    int map_fd = bpf_object__find_map_fd_by_name(obj, "events");
    struct ring_buffer *rb = ring_buffer__new(map_fd, on_event, NULL, NULL);
    if (!rb) {
        perror("ring_buffer__new");
        bpf_link__destroy(link);
        bpf_object__close(obj);
        return 1;
    }

    printf("READY\n");
    fflush(stdout);
    while (!stop) {
        int err = ring_buffer__poll(rb, 100);
        if (err < 0 && err != -EINTR)
            break;
    }

    ring_buffer__free(rb);
    bpf_link__destroy(link);
    bpf_object__close(obj);
    close(journal_fd);
    return 0;
}
