// clean-exec PROGRAM [ARG]...: starts PROGRAM without the environment of the unit.
//
// systemd gives a `+` command of a unit root on the host, and also the ENV of the item. A
// variable such as LD_PRELOAD or BASH_ENV would then run code of the item as root. This program
// is linked statically, so no loader reads those variables before it drops them.
// Nothing passes, not even SERVICE_RESULT: the ENV of the item overrides what systemd sets.
#include <stdio.h>
#include <unistd.h>

int main(int argc, char **argv) {
    char *clean[] = {"PATH=/run/current-system/sw/bin:/nix/var/nix/profiles/default/bin:/usr/sbin:/usr/bin:/sbin:/bin", NULL};
    if (argc < 2 || argv[1][0] != '/') {
        fputs("usage: clean-exec /PROGRAM [ARG]...\n", stderr);
        return 2;
    }
    if (chdir("/")) { perror("clean-exec: /"); return 126; }
    execve(argv[1], argv + 1, clean);
    perror(argv[1]);
    return 127;
}
