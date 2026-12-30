#include <signal.h>
#include <stddef.h>
#include <stdint.h>
#include <string.h>

typedef uint32_t (*WingsScalarEntry)(int64_t, int64_t, int64_t, int64_t, const int64_t *, void *);
typedef uint32_t (*WingsDirectEntry)(int64_t, int64_t, int64_t, int64_t, const uint32_t *, void *);

typedef struct {
    WingsScalarEntry initializer;
    const WingsScalarEntry *handlers;
    size_t handler_count;
    const WingsDirectEntry *direct_handlers;
    const uint64_t *direct_meta;
    size_t direct_meta_bytes;
} WingsLinkedActor;

extern const unsigned char wings_manifest[];
extern int wings_start_linked(
    const unsigned char *,
    size_t,
    const WingsLinkedActor *,
    size_t,
    uint64_t,
    void (*)(void *)
);

#include "entries.h"

static void configure(void *drivers) {
#define LINK(name) extern void wings_link_##name(void *); wings_link_##name(drivers)
#include "drivers.h"
}

int main(int argc, char **argv) {
    signal(SIGPIPE, SIG_IGN);
#ifdef WINGS_NATIVE
    extern int wings_port(int, char **);
    if (argc == 4 && !strcmp(argv[1], "--wings-native-port")) return wings_port(argc, argv);
#endif
    return wings_start_linked(
        wings_manifest,
        MANIFEST_LENGTH,
        wings_linked_actors,
        sizeof(wings_linked_actors) / sizeof(wings_linked_actors[0]),
        (uint64_t)IMAGE_BYTES,
        configure
    );
}
