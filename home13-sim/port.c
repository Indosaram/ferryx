#include <netinet/in.h>
#include <stdlib.h>
#include <sys/socket.h>
// The gateway's fixed port belongs to this Mac's real Ferryx: the throwaway computer takes the next free one.
static int other_port(int fd, const struct sockaddr *a, socklen_t n) {
  if (a && a->sa_family == AF_INET && n >= sizeof(struct sockaddr_in)) {
    struct sockaddr_in in = *(const struct sockaddr_in *)a;
    if (ntohs(in.sin_port) == 43821) { in.sin_port = htons(atoi(getenv("FERRYX_DIRECT_LOCAL_PORT")) + 20); return bind(fd, (struct sockaddr *)&in, sizeof in); }
  }
  return bind(fd, a, n);
}
__attribute__((used, section("__DATA,__interpose"))) static struct { const void *to, *from; } map = { (const void *)other_port, (const void *)bind };
