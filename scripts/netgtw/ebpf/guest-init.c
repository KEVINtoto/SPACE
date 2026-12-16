// SPDX-License-Identifier: Apache-2.0
#include <arpa/inet.h>
#include <net/if.h>
#include <net/route.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/reboot.h>
#include <unistd.h>

static void check(int success, const char *step)
{
    if (!success) {
        perror(step);
        reboot(RB_AUTOBOOT);
        _exit(1);
    }
}

static void address(struct sockaddr *output, const char *ip)
{
    struct sockaddr_in addr = {.sin_family = AF_INET};
    check(inet_pton(AF_INET, ip, &addr.sin_addr) == 1, "inet_pton");
    memcpy(output, &addr, sizeof(addr));
}

static void configure_network(void)
{
    int fd = socket(AF_INET, SOCK_DGRAM, 0);
    check(fd >= 0, "config socket");
    struct ifreq link = {.ifr_name = "eth0"};
    address(&link.ifr_addr, "192.0.2.2");
    check(ioctl(fd, SIOCSIFADDR, &link) == 0, "SIOCSIFADDR");
    address(&link.ifr_netmask, "255.255.255.0");
    check(ioctl(fd, SIOCSIFNETMASK, &link) == 0, "SIOCSIFNETMASK");
    check(ioctl(fd, SIOCGIFFLAGS, &link) == 0, "SIOCGIFFLAGS");
    link.ifr_flags |= IFF_UP;
    check(ioctl(fd, SIOCSIFFLAGS, &link) == 0, "SIOCSIFFLAGS");

    struct rtentry route = {.rt_flags = RTF_UP | RTF_GATEWAY, .rt_dev = "eth0"};
    address(&route.rt_dst, "0.0.0.0");
    address(&route.rt_genmask, "0.0.0.0");
    address(&route.rt_gateway, "192.0.2.1");
    check(ioctl(fd, SIOCADDRT, &route) == 0, "SIOCADDRT");
    close(fd);
}

static void echo(int type)
{
    int fd = socket(AF_INET, type, 0);
    check(fd >= 0, "echo socket");
    struct timeval timeout = {.tv_sec = 3};
    check(setsockopt(fd, SOL_SOCKET, SO_RCVTIMEO, &timeout, sizeof(timeout)) == 0,
          "SO_RCVTIMEO");
    check(setsockopt(fd, SOL_SOCKET, SO_SNDTIMEO, &timeout, sizeof(timeout)) == 0,
          "SO_SNDTIMEO");

    struct sockaddr_in dest = {.sin_family = AF_INET, .sin_port = htons(18080)};
    check(inet_pton(AF_INET, "203.0.113.10", &dest.sin_addr) == 1, "echo address");
    check(connect(fd, (void *)&dest, sizeof(dest)) == 0, "echo connect");
    const char message[] = "firecracker";
    char reply[sizeof(message)] = {0};
    check(send(fd, message, sizeof(message), 0) == sizeof(message), "echo send");
    check(recv(fd, reply, sizeof(reply), MSG_WAITALL) == sizeof(reply), "echo recv");
    check(memcmp(reply, message, sizeof(reply)) == 0, "echo payload");
    close(fd);
}

int main(void)
{
    configure_network();
    echo(SOCK_STREAM);
    echo(SOCK_DGRAM);
    puts("SPACE_FIRECRACKER_TCP_UDP_OK");
    fflush(stdout);
    reboot(RB_AUTOBOOT);
    return EXIT_FAILURE;
}
