#define _POSIX_C_SOURCE 200809L
#include <errno.h>
#include <inttypes.h>
#include <poll.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <time.h>

enum { CONCURRENCY = 64, MAX_POOL = 4096, LAST_BUCKET = 1000000 };
static const char request[] = "POST /get HTTP/1.1\r\nHost: localhost\r\n"
                              "Content-Type: application/json\r\nContent-Length: 2\r\n\r\n[]";
static const char reply[] = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n"
                            "Content-Length: 12\r\nConnection: keep-alive\r\n\r\n{\"reply\":0}\n";
static uint64_t histogram[LAST_BUCKET + 1];

static uint64_t clock_ns(clockid_t source) {
    struct timespec stamp;
    if (clock_gettime(source, &stamp)) exit(1);
    return (uint64_t)stamp.tv_sec * 1000000000 + stamp.tv_nsec;
}

static int percentile(uint64_t rank) {
    for (int bucket = 0; bucket <= LAST_BUCKET; ++bucket) {
        if (histogram[bucket] >= rank) return bucket;
        rank -= histogram[bucket];
    }
    return LAST_BUCKET;
}

static int run(const int *pool, int count, clockid_t server, int seconds, int report) {
    struct pollfd lanes[CONCURRENCY];
    uint64_t started[CONCURRENCY];
    size_t received[CONCURRENCY] = {0};
    int cursor[CONCURRENCY];
    int active = CONCURRENCY;
    uint64_t completed = 0;
    const uint64_t server_start = clock_ns(server);
    const uint64_t client_start = clock_ns(CLOCK_PROCESS_CPUTIME_ID);
    const uint64_t start = clock_ns(CLOCK_MONOTONIC);
    const uint64_t deadline = start + (uint64_t)seconds * 1000000000;
    for (int lane = 0; lane < CONCURRENCY; ++lane) {
        cursor[lane] = lane;
        lanes[lane] = (struct pollfd){.fd = pool[lane], .events = POLLIN};
        started[lane] = clock_ns(CLOCK_MONOTONIC);
        if (send(pool[lane], request, sizeof(request) - 1, MSG_NOSIGNAL) != sizeof(request) - 1) return 1;
    }
    while (active) {
        int ready = poll(lanes, CONCURRENCY, 5000);
        if (ready < 0 && errno == EINTR) continue;
        if (ready <= 0) return 1;
        for (int lane = 0; lane < CONCURRENCY && ready; ++lane) {
            struct pollfd *item = &lanes[lane];
            if (!item->revents) continue;
            --ready;
            char data[sizeof(reply)];
            ssize_t size = recv(item->fd, data, sizeof(data), 0);
            if (size <= 0 || (size_t)size > sizeof(reply) - 1 - received[lane] ||
                memcmp(data, reply + received[lane], (size_t)size)) return 1;
            received[lane] += (size_t)size;
            if (received[lane] != sizeof(reply) - 1) continue;
            uint64_t now = clock_ns(CLOCK_MONOTONIC);
            uint64_t latency = (now - started[lane] + 999) / 1000;
            if (report) ++histogram[latency < LAST_BUCKET ? latency : LAST_BUCKET];
            ++completed;
            if (now >= deadline) {
                item->fd = -1;
                --active;
                continue;
            }
            received[lane] = 0;
            cursor[lane] = (cursor[lane] + CONCURRENCY) % count;
            item->fd = pool[cursor[lane]];
            started[lane] = clock_ns(CLOCK_MONOTONIC);
            if (send(item->fd, request, sizeof(request) - 1, MSG_NOSIGNAL) != sizeof(request) - 1) return 1;
        }
    }
    double elapsed = (clock_ns(CLOCK_MONOTONIC) - start) / 1e9;
    if (report) {
        double server_cpu = (clock_ns(server) - server_start) / 1e3 / completed;
        double client_cpu = (clock_ns(CLOCK_PROCESS_CPUTIME_ID) - client_start) / 1e3 / completed;
        printf("{\"concurrency\":%d,\"pool\":%d,\"requests\":%" PRIu64
               ",\"qps\":%.1f,\"server_cpu_us\":%.3f,\"client_cpu_us\":%.3f,\"p99_us\":%d,\"p999_us\":%d}\n",
               CONCURRENCY, count, completed, completed / elapsed,
               server_cpu, client_cpu,
               percentile((completed * 99 + 99) / 100), percentile((completed * 999 + 999) / 1000));
    }
    return 0;
}

int main(int argc, char **argv) {
    int count = argc - 2;
    if (count < CONCURRENCY || count > MAX_POOL || count % CONCURRENCY) return 2;
    char *end;
    long pid = strtol(argv[1], &end, 10);
    clockid_t server;
    if (*end || pid <= 0 || pid > INT32_MAX || clock_getcpuclockid((pid_t)pid, &server)) return 2;
    int pool[MAX_POOL];
    for (int index = 0; index < count; ++index) {
        long fd = strtol(argv[index + 2], &end, 10);
        if (*end || fd < 3 || fd >= 1048576) return 2;
        pool[index] = (int)fd;
    }
    if (run(pool, count, server, 1, 0) || run(pool, count, server, 5, 1)) {
        fputs("keep-alive load: failed I/O, timeout or invalid HTTP Counter response\n", stderr);
        return 1;
    }
    return 0;
}
