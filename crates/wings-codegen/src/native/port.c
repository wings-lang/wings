#include <math.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <ctype.h>

#define FRAME_LIMIT 65536

static int reply(const void *bytes, size_t size) {
    if (size > FRAME_LIMIT || (size && !bytes)) return 0;
    unsigned char header[] = {0, size >> 16, size >> 8, size};
    return fwrite(header, 1, 4, stdout) == 4 &&
        (!size || fwrite(bytes, 1, size, stdout) == size) && fflush(stdout) == 0;
}

static int parse_real(const unsigned char *data, size_t size, double *value) {
    if (!size || size > 64) return 0;
    char *end;
    *value = strtod((const char *)data, &end);
    return (const unsigned char *)end == data + size && isfinite(*value);
}

static int real(double value) {
    char buffer[64];
    if (!isfinite(value)) return 0;
    int length = snprintf(buffer, sizeof(buffer), "%.17g", value);
    return length > 0 && length < (int)sizeof(buffer) && reply(buffer, length);
}

static int integer(int64_t value) {
    unsigned char bytes[8];
    for (int index = 0; index < 8; index++) bytes[7 - index] = (uint64_t)value >> (index * 8);
    return reply(bytes, sizeof(bytes));
}

static int read_int(const unsigned char **data, size_t *size, int64_t *result) {
    if (*size < 8) return 0;
    uint64_t value = 0;
    for (int index = 0; index < 8; index++) value = value << 8 | (*data)[index];
    *data += 8;
    *size -= 8;
    *result = (int64_t)value;
    return 1;
}

static int read_buffer(const unsigned char **data, size_t *size, const unsigned char **result, int *length) {
    int64_t count;
    if (!read_int(data, size, &count) || count < 0 || (uint64_t)count >= *size || (*data)[count]) return 0;
    *result = *data;
    *length = (int)count;
    *data += count + 1;
    *size -= count + 1;
    return 1;
}

static int string_reply(const char *text) {
    if (!text) return 0;
    size_t size = 0;
    while (size <= FRAME_LIMIT && text[size]) size++;
    return reply(text, size);
}

static int dispatch(const char *alias, const char *config, const char *method,
                    const unsigned char *data, size_t size);

int wings_port(int argc, char **argv) {
    if (argc != 4 || strcmp(argv[1], "--wings-native-port")) return 1;
    unsigned char header[4], frame[FRAME_LIMIT + 1];
    while (fread(header, 1, 4, stdin) == 4) {
        uint32_t length = (uint32_t)header[0] << 24 | header[1] << 16 | header[2] << 8 | header[3];
        if (!length || length > FRAME_LIMIT || fread(frame, 1, length, stdin) != length) return 1;
        frame[length] = 0;
        const unsigned char *end = memchr(frame, 0, length);
        if (!end || !dispatch(argv[2], argv[3], (const char *)frame, end + 1,
                              frame + length - (end + 1))) return 1;
    }
    return ferror(stdin) ? 1 : 0;
}

#ifdef PORT_MAIN
int main(int argc, char **argv) {
    return wings_port(argc, argv);
}
#endif
