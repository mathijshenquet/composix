// serve PORT | ask ROUNDS ADDRESS PORT...: UDP echo. `ask` takes the ports in turn, so that a busy host hits all alike.
#include <arpa/inet.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <unistd.h>

static int by_value(const void *a, const void *b) {
    double x = *(const double *)a, y = *(const double *)b;
    return (x > y) - (x < y);
}

static double now(void) {
    struct timespec t;
    clock_gettime(CLOCK_MONOTONIC, &t);
    return t.tv_sec * 1e6 + t.tv_nsec / 1e3;
}

static void stop(int signal) { (void)signal; _exit(0); }

int main(int argc, char **argv) {
    char buffer[256] = {0};
    int fd = socket(AF_INET, SOCK_DGRAM, 0);
    struct sockaddr_in peer = {.sin_family = AF_INET};
    signal(SIGTERM, stop);
    if (argc == 3 && !strcmp(argv[1], "serve")) {
        peer.sin_port = htons(atoi(argv[2]));
        if (bind(fd, (void *)&peer, sizeof peer)) { perror("bind"); return 1; }
        for (;;) {
            socklen_t size = sizeof peer;
            struct timespec t;
            ssize_t n = recvfrom(fd, buffer, sizeof buffer, 0, (void *)&peer, &size);
            clock_gettime(CLOCK_REALTIME, &t);
            if (n > 0) sendto(fd, buffer, n, 0, (void *)&peer, size);
        }
    }
    int rounds = atoi(argv[2]), ports = argc - 4;
    struct timeval limit = {.tv_sec = 1};
    setsockopt(fd, SOL_SOCKET, SO_RCVTIMEO, &limit, sizeof limit);
    inet_pton(AF_INET, argv[3], &peer.sin_addr);
    double *took = malloc(sizeof(double) * rounds * ports);
    for (int i = 0; i < rounds; i++)
        for (int k = 0; k < ports; k++) {
            int p = (i + k) % ports; // no port always follows the same one
            peer.sin_port = htons(atoi(argv[4 + p]));
            double start = now();
            sendto(fd, buffer, 200, 0, (void *)&peer, sizeof peer);
            if (recv(fd, buffer, sizeof buffer, 0) < 0) { fprintf(stderr, "no answer from %s\n", argv[4 + p]); return 1; }
            took[p * rounds + i] = now() - start;
            usleep(50); // the server sleeps again, as it does between real messages
        }
    for (int p = 0; p < ports; p++) {
        double *t = took + p * rounds;
        qsort(t, rounds, sizeof *t, by_value);
        printf("%s %.2f %.2f %.2f\n", argv[4 + p], t[rounds / 2], t[rounds * 9 / 10], t[rounds * 99 / 100]);
    }
}
