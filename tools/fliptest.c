/*
 * fliptest — page-flip completion probe for the nvdriver display path.
 *
 * Opens the nvidia-drm card, picks the connected connector's preferred mode,
 * allocates two dumb buffers and issues DRM_MODE_PAGE_FLIP_EVENT flips while
 * counting completion events. Prints RESULT submitted=N completed=M
 * timeouts=K; exits 0 only when every requested flip completed.
 *
 * Evidence use (round 36, GA102 + 580.196.07 userspace, nvidia_rs core):
 *   card=/dev/dri/card1 conn=130 crtc=64 mode=3840x2160@60
 *   10 flips, completions at 16.7 ms cadence, MSI fires 9->21, timeouts=0.
 *
 * Build: gcc -O2 -I/usr/include/libdrm -o fliptest tools/fliptest.c -ldrm
 * Run:   sudo ./fliptest [count]     (needs DRM master; no display manager)
 */
#include <xf86drm.h>
#include <xf86drmMode.h>
#include <errno.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <fcntl.h>
#include <unistd.h>
#include <poll.h>
#include <sys/mman.h>

static int expect_crtc = -1;
static volatile int flips_done = 0;
static void flip_handler(int fd, unsigned seq, unsigned sec, unsigned usec, void *data) {
    (void)fd; (void)data;
    printf("flip_complete seq=%u t=%u.%06u\n", seq, sec, usec);
    flips_done++;
}

int main(int argc, char **argv) {
    int want = 60;
    if (argc > 1) {
        char *end = NULL;
        long parsed;
        errno = 0;
        parsed = strtol(argv[1], &end, 10);
        if (errno != 0 || end == argv[1] || *end != '\0' || parsed <= 0 ||
            parsed > 1000000) {
            fprintf(stderr, "fliptest: flip count must be 1..1000000, got '%s'\n",
                    argv[1]);
            return 2;
        }
        want = (int)parsed;
    }
    int fd = -1; char path[32];
    for (int i = 0; i < 4 && fd < 0; i++) {
        snprintf(path, sizeof path, "/dev/dri/card%d", i);
        int f = open(path, O_RDWR);
        if (f < 0) continue;
        drmVersionPtr v = drmGetVersion(f);
        if (v && strcmp(v->name, "nvidia-drm") == 0) fd = f;
        else close(f);
    }
    if (fd < 0) { printf("no nvidia-drm card\n"); return 1; }
    drmModeRes *res = drmModeGetResources(fd);
    if (!res) { printf("no resources\n"); return 1; }
    drmModeConnector *conn = NULL;
    for (int i = 0; i < res->count_connectors; i++) {
        drmModeConnector *c = drmModeGetConnector(fd, res->connectors[i]);
        if (!c) continue;
        if (c->connection == DRM_MODE_CONNECTED && c->count_modes > 0 &&
            (!conn || c->modes[0].hdisplay > conn->modes[0].hdisplay)) {
            if (conn) drmModeFreeConnector(conn);
            conn = c;
        } else drmModeFreeConnector(c);
    }
    if (!conn) { printf("no connected connector\n"); return 1; }
    drmModeEncoder *enc = conn->encoder_id ? drmModeGetEncoder(fd, conn->encoder_id) : NULL;
    int crtc_id = enc && enc->crtc_id ? enc->crtc_id : res->crtcs[0];
    drmModeModeInfo mode = conn->modes[0];
    printf("card=%s conn=%u crtc=%d mode=%ux%u@%u\n", path, conn->connector_id, crtc_id,
           mode.hdisplay, mode.vdisplay, mode.vrefresh);
    uint32_t handles[2], pitches[2]; uint64_t sizes[2], offsets[2]; unsigned fbs[2]; void *maps[2];
    for (int i = 0; i < 2; i++) {
        if (drmModeCreateDumbBuffer(fd, mode.hdisplay, mode.vdisplay, 32, 0, &handles[i], &pitches[i], &sizes[i])) { printf("dumb fail\n"); return 1; }
        if (drmModeMapDumbBuffer(fd, handles[i], &offsets[i])) { printf("map fail\n"); return 1; }
        maps[i] = mmap(0, sizes[i], PROT_READ|PROT_WRITE, MAP_SHARED, fd, offsets[i]);
        if (maps[i] == MAP_FAILED) { perror("mmap"); return 1; }
        memset(maps[i], i ? 0x20 : 0x80, sizes[i]);
        if (drmModeAddFB(fd, mode.hdisplay, mode.vdisplay, 24, 32, pitches[i], handles[i], &fbs[i])) { printf("addfb fail\n"); return 1; }
    }
    if (drmModeSetCrtc(fd, crtc_id, fbs[0], 0, 0, &conn->connector_id, 1, &mode)) { perror("setcrtc"); return 1; }
    drmEventContext ctx; memset(&ctx, 0, sizeof ctx);
    ctx.version = 2; ctx.page_flip_handler = flip_handler;
    int submitted = 0, timeouts = 0;
    while (flips_done < want) {
        if (submitted - flips_done < 2 && submitted < want) {
            int r = drmModePageFlip(fd, crtc_id, fbs[submitted % 2], DRM_MODE_PAGE_FLIP_EVENT, NULL);
            if (r) { perror("pageflip"); break; }
            submitted++;
        }
        struct pollfd p = { .fd = fd, .events = POLLIN };
        if (poll(&p, 1, 2000) <= 0) { timeouts++; if (timeouts > 3) { printf("TIMEOUTS\n"); break; } continue; }
        drmHandleEvent(fd, &ctx);
    }
    printf("RESULT submitted=%d completed=%d timeouts=%d\n", submitted, flips_done, timeouts);
    return flips_done >= want ? 0 : 2;
}
