// Leads one process's connections to the relay through a gate of its own (agent.py --gate), so the
// harness can cut a single machine off where the host has no network namespaces. Linux, LD_PRELOAD.
#define _GNU_SOURCE
#include <arpa/inet.h>
#include <dlfcn.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>

int connect(int fd, const struct sockaddr *to, socklen_t size) {
    int (*real)(int, const struct sockaddr *, socklen_t) = (int (*)(int, const struct sockaddr *, socklen_t))dlsym(RTLD_NEXT, "connect");
    const char *relay = getenv("PSLQA_RELAY_PORT"), *gate = getenv("PSLQA_GATE_PORT");
    if (relay && gate && to && size >= sizeof(struct sockaddr_in) && to->sa_family == AF_INET) {
        struct sockaddr_in led;
        memcpy(&led, to, sizeof led);
        if (led.sin_addr.s_addr == htonl(INADDR_LOOPBACK) && ntohs(led.sin_port) == atoi(relay)) {
            led.sin_port = htons(atoi(gate));
            return real(fd, (const struct sockaddr *)&led, sizeof led);
        }
    }
    return real(fd, to, size);
}
