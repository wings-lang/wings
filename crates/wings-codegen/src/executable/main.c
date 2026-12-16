#include <signal.h>
#include <stddef.h>
#include <string.h>

extern const unsigned char wings_manifest[], wings_object[];
extern int wings_start(const unsigned char *, size_t, const unsigned char *, size_t);

int main(int argc, char **argv) {
    signal(SIGPIPE, SIG_IGN);
#ifdef WINGS_NATIVE
    extern int wings_port(int, char **);
    if (argc == 4 && !strcmp(argv[1], "--wings-native-port")) return wings_port(argc, argv);
#endif
    return wings_start(wings_manifest, MANIFEST_LENGTH, wings_object, OBJECT_LENGTH);
}
