// clean-exec PROGRAM [ARG]...: starts PROGRAM without the environment of the unit.
//
// systemd gives a `+` command of a unit root on the host, and also the ENV of the item. A
// variable such as LD_PRELOAD or BASH_ENV would then run code of the item as root. This program
// is linked statically, so no loader reads those variables before it drops them.
// As root it also leaves the mounts of the unit, where the item and the service decide what is in
// /etc and elsewhere, and takes those of the host.
// Nothing passes, not even SERVICE_RESULT: the ENV of the item overrides what systemd sets.
#define _GNU_SOURCE
#include <sched.h>
#include <stdio.h>
#include <sys/syscall.h>
#include <unistd.h>

int main(int argc, char **argv) {
    char *clean[] = {"PATH=/run/current-system/sw/bin:/nix/var/nix/profiles/default/bin:/usr/sbin:/usr/bin:/sbin:/bin", NULL};
    if (argc < 2 || argv[1][0] != '/') {
        fputs("usage: clean-exec /PROGRAM [ARG]...\n", stderr);
        return 2;
    }
    if (geteuid() == 0) {
        // Only the host's manager starts this. In a PID namespace of its own, PID 1 would be the service.
        if (getppid() != 1) { fputs("clean-exec: root, but not started by the system manager\n", stderr); return 126; }
        int host = syscall(SYS_pidfd_open, 1, 0);
        if (host < 0 || setns(host, CLONE_NEWNS)) { perror("clean-exec: the mounts of the host"); return 126; }
        close(host);
    }
    if (chdir("/")) { perror("clean-exec: /"); return 126; }
    execve(argv[1], argv + 1, clean);
    perror(argv[1]);
    return 127;
}
