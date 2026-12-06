#include <errno.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

struct device { int unused; };
struct firmware { size_t size; const unsigned char *data; };
static const char *root;
static int direct_calls, legacy_calls, direct_error;
static struct firmware storage;

static int load(const struct firmware **firmware, const char *name)
{
    char path[4096];
    FILE *stream;
    long size;
    unsigned char *data;
    int length = snprintf(path, sizeof(path), "%s/%s", root, name);
    if (length < 0 || (size_t)length >= sizeof(path))
        return -ENAMETOOLONG;
    stream = fopen(path, "rb");
    if (!stream)
        return -errno;
    if (fseek(stream, 0, SEEK_END) || (size = ftell(stream)) < 0 ||
        fseek(stream, 0, SEEK_SET)) {
        fclose(stream);
        return -EIO;
    }
    data = malloc(size ? (size_t)size : 1);
    if (!data) {
        fclose(stream);
        return -ENOMEM;
    }
    if (fread(data, 1, (size_t)size, stream) != (size_t)size) {
        free(data);
        fclose(stream);
        return -EIO;
    }
    fclose(stream);
    storage.size = (size_t)size;
    storage.data = data;
    *firmware = &storage;
    return 0;
}

static int request_firmware_direct(const struct firmware **firmware,
                                   const char *name, struct device *device)
{
    (void)device;
    direct_calls++;
    return direct_error ? direct_error : load(firmware, name);
}

static int request_firmware(const struct firmware **firmware,
                            const char *name, struct device *device)
{
    (void)device;
    legacy_calls++;
    return load(firmware, name);
}

#include "../../kernel-open/nvidia/firmware_store.h"

int main(int argc, char **argv)
{
    const struct firmware *firmware = NULL;
    struct device device = {0};
    int error;
    if (argc != 4)
        return 2;
    root = argv[1];
    direct_error = atoi(argv[3]);
    error = nv_rs_request_gsp_firmware(&firmware, argv[2], &device);
    printf("%d %d %d %zu %d\n", error, direct_calls, legacy_calls,
           firmware ? firmware->size : 0,
           firmware && firmware->size ? firmware->data[0] : -1);
    if (firmware)
        free((void *)firmware->data);
    return 0;
}
