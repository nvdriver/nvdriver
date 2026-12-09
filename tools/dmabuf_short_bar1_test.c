/*
 * Live short-BAR1 dma-buf export probe for the typed BAR1 lease stack.
 *
 * Build:
 *   cc -O2 -Wall -Wextra -o /tmp/dmabuf_short_bar1_test tools/dmabuf_short_bar1_test.c
 *
 * Run with the typed+B1 nvidia_rs module loaded on a GPU whose BAR1 is 256 MiB
 * (e.g. RTX 3090 with Resizable BAR off). The probe allocates 300 MiB of video
 * memory, exports a 1 MiB slice at +256 MiB -- physical 0x16200000, beyond the
 * 256 MiB identity window -- 1,100 times, and closes each dma-buf fd. The BAR1
 * lease table has 1,024 slots, so a leaked lease fails before the loop ends.
 * A second sweep exports 300 distinct 1 MiB slices across the whole object;
 * their combined mapped size exceeds the 256 MiB remapping window, so a leaked
 * BAR1 window also fails.
 *
 * Expected: `exports ok=1100/1100`, `sweep exports ok=300/300`, exit 0.
 */
#include <errno.h>
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/ioctl.h>
#include <unistd.h>

#define NODE "/dev/nvidiactl"
#define NV_IOCTL_MAGIC 'F'
#define NV_ESC_RM_FREE 0x29
#define NV_ESC_RM_CONTROL 0x2a
#define NV_ESC_RM_ALLOC 0x2b
#define NV_ESC_EXPORT_TO_DMABUF_FD 0xd9
#define EXPORT_IOCTL_SIZE 2608
#define ESC(nr, size) _IOC(_IOC_READ | _IOC_WRITE, NV_IOCTL_MAGIC, (nr), (size))

struct nvos64 {
    uint32_t root, parent, object, klass;
    uint64_t params, rights;
    uint32_t size, flags, status, pad;
};
struct nvos54 {
    uint32_t client, object, cmd, flags;
    uint64_t params;
    uint32_t size, status;
};
struct nvos00 {
    uint32_t root, parent, object, status;
};

static uint32_t rm_alloc(int fd, uint32_t root, uint32_t parent, uint32_t obj, uint32_t cls,
                         void *params, uint32_t size, uint32_t *out_obj) {
    struct nvos64 p = {0};
    p.root = root;
    p.parent = parent;
    p.object = obj;
    p.klass = cls;
    p.params = (uint64_t)(uintptr_t)params;
    p.size = size;
    p.status = 0xdddddddd;
    if (ioctl(fd, ESC(NV_ESC_RM_ALLOC, sizeof p), &p) < 0)
        return 0xffff0000u | (uint32_t)errno;
    if (out_obj)
        *out_obj = p.object;
    return p.status;
}

static uint32_t rm_control(int fd, uint32_t client, uint32_t obj, uint32_t cmd,
                           void *params, uint32_t size) {
    struct nvos54 p = {0};
    p.client = client;
    p.object = obj;
    p.cmd = cmd;
    p.params = (uint64_t)(uintptr_t)params;
    p.size = size;
    p.status = 0xdddddddd;
    if (ioctl(fd, ESC(NV_ESC_RM_CONTROL, sizeof p), &p) < 0)
        return 0xffff0000u | (uint32_t)errno;
    return p.status;
}

static uint32_t rm_free(int fd, uint32_t root, uint32_t parent, uint32_t obj) {
    struct nvos00 p = {0};
    p.root = root;
    p.parent = parent;
    p.object = obj;
    p.status = 0xdddddddd;
    if (ioctl(fd, ESC(NV_ESC_RM_FREE, sizeof p), &p) < 0)
        return 0xffff0000u | (uint32_t)errno;
    return p.status;
}

static int is_ok(uint32_t st) { return st == 0; }

/* Exports `[off, off + size)` of the video memory and returns the dma-buf fd,
 * or a negative errno. The caller closes the fd. */
static int export_slice(int fd, uint32_t client, uint32_t h_vid, uint64_t off,
                        uint64_t size) {
    uint8_t exp[EXPORT_IOCTL_SIZE];
    memset(exp, 0, sizeof exp);
    *(int32_t *)&exp[0] = -1;
    *(uint32_t *)&exp[4] = client;
    *(uint32_t *)&exp[8] = 1;  /* totalObjects */
    *(uint32_t *)&exp[12] = 1; /* numObjects */
    *(uint32_t *)&exp[16] = 0; /* index */
    *(uint64_t *)&exp[24] = size;
    exp[32] = 0; /* mappingType */
    exp[33] = 0; /* allowMmap */
    *(uint32_t *)&exp[36] = h_vid;
    *(uint64_t *)&exp[552] = off;
    *(uint64_t *)&exp[1576] = size;
    errno = 0;
    int rc = ioctl(fd, ESC(NV_ESC_EXPORT_TO_DMABUF_FD, EXPORT_IOCTL_SIZE), exp);
    int efd = *(int32_t *)&exp[0];
    uint32_t est = *(uint32_t *)&exp[2600];
    if (rc != 0) {
        if (efd >= 0)
            close(efd);
        return -errno;
    }
    if (est != 0) {
        if (efd >= 0)
            close(efd);
        return -EIO;
    }
    return efd >= 0 ? efd : -EBADF;
}

int main(void) {
    int fd = open(NODE, O_RDWR | O_CLOEXEC);
    if (fd < 0) {
        perror("open " NODE);
        return 2;
    }
    int gpu_fd = open("/dev/nvidia0", O_RDWR | O_CLOEXEC);
    if (gpu_fd < 0) {
        perror("open /dev/nvidia0");
        return 2;
    }

    uint32_t client = 0, status;
    status = rm_alloc(fd, 0, 0, 0, 0, NULL, 0, &client);
    if (!is_ok(status) || client == 0) {
        printf("client=0x%x status=0x%x\n", client, status);
        return 1;
    }

    uint32_t gpu_ids[96], attach[33];
    memset(gpu_ids, 0xff, sizeof gpu_ids);
    status = rm_control(fd, client, client, 0x00000214u, gpu_ids, sizeof gpu_ids);
    if (!is_ok(status) || gpu_ids[0] == 0xffffffffu) {
        printf("gpu query status=0x%x\n", status);
        return 1;
    }
    memset(attach, 0xff, sizeof attach);
    attach[0] = gpu_ids[0];
    attach[32] = 0;
    status = rm_control(fd, client, client, 0x00000215u, attach, sizeof attach);
    if (!is_ok(status)) {
        printf("attach status=0x%x\n", status);
        return 1;
    }

    uint32_t h_dev = 0x10001, h_sub = 0x20001, h_vid = 0x30001;
    uint32_t dev_params[14] = {0};
    dev_params[1] = client; /* hClientShare */
    dev_params[12] = 2;     /* vaMode */
    status = rm_alloc(fd, client, client, h_dev, 0x0080u, dev_params, sizeof dev_params, NULL);
    if (!is_ok(status)) {
        printf("device status=0x%x\n", status);
        return 1;
    }
    uint32_t sub_params[1] = {0};
    status = rm_alloc(fd, client, h_dev, h_sub, 0x2080u, sub_params, sizeof sub_params, NULL);
    if (!is_ok(status)) {
        printf("subdevice status=0x%x\n", status);
        return 1;
    }

    uint8_t vid[128];
    memset(vid, 0, sizeof vid);
    *(uint32_t *)&vid[0] = client;           /* owner */
    *(uint32_t *)&vid[24] = 0x00020000u;     /* flags/attr */
    *(uint64_t *)&vid[64] = 0x12c00000ull;   /* 300 MiB, spans the identity window */
    status = rm_alloc(fd, client, h_dev, h_vid, 0x40u, vid, sizeof vid, NULL);
    printf("video alloc status=0x%x size=0x%llx offset=0x%llx limit=0x%llx\n", status,
           (unsigned long long)*(uint64_t *)&vid[64],
           (unsigned long long)*(uint64_t *)&vid[80],
           (unsigned long long)*(uint64_t *)&vid[88]);
    if (!is_ok(status))
        return 1;

    uint64_t export_off = 0x10000000ull; /* 256 MiB into the object */
    uint64_t export_size = 0x100000ull;  /* 1 MiB, fits the 256 MiB BAR1 */
    int ok = 0;
    for (int i = 0; i < 1100; i++) {
        int efd = export_slice(fd, client, h_vid, export_off, export_size);
        if (efd < 0) {
            printf("export %d failed errno=%d\n", i, -efd);
            break;
        }
        close(efd);
        ok++;
        usleep(1000);
    }
    printf("exports ok=%d/1100\n", ok);

    /* Distinct 1 MiB slices covering the whole 300 MiB object: their combined
     * mapped size exceeds the 256 MiB remapping window, so a leaked BAR1 window
     * (not a lease slot) fails before the sweep ends. */
    int sweep_ok = 0;
    for (int i = 0; i < 300; i++) {
        uint64_t off = (uint64_t)i << 20;
        int efd = export_slice(fd, client, h_vid, off, export_size);
        if (efd < 0) {
            printf("sweep %d failed errno=%d\n", i, -efd);
            break;
        }
        close(efd);
        sweep_ok++;
        usleep(1000);
    }
    printf("sweep exports ok=%d/300\n", sweep_ok);

    (void)rm_free(fd, client, h_dev, h_vid);
    (void)rm_free(fd, client, h_dev, h_sub);
    (void)rm_free(fd, client, client, h_dev);
    (void)rm_free(fd, 0, 0, client);
    close(gpu_fd);
    close(fd);
    return ok == 1100 && sweep_ok == 300 ? 0 : 1;
}
