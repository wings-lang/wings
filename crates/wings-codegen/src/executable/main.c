#include <signal.h>
#include <stddef.h>

extern const unsigned char wings_manifest[], wings_object[];
extern int wings_start(const unsigned char *, size_t, const unsigned char *, size_t);

int main(void) {
    signal(SIGPIPE, SIG_IGN);
    return wings_start(wings_manifest, MANIFEST_LENGTH, wings_object, OBJECT_LENGTH);
}
