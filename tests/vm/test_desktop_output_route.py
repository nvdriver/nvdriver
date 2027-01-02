"""Exercise the desktop DRM probe on a two-CRTC topology with a disconnected first port."""

from pathlib import Path
import subprocess
import tempfile
import unittest

if __package__:
    from .cc_helper import cc_cmd, run_probe
else:
    from cc_helper import cc_cmd, run_probe

ROOT = Path(__file__).resolve().parents[2]
FIXTURE = r'''
#include <assert.h>
#include <stdarg.h>
#include <sys/ioctl.h>
#include <sys/stat.h>
#include <fcntl.h>
#include <string.h>
#include <errno.h>
#include <stdio.h>
static char opened[64][256];
static int nopened;
static char card_file[64], ms_file[64], other_card_file[64];
static int guarded_open(const char *path, int flags, ...) {
    /* nothing here may reach a real node: device paths are redirected to temporary files or fail */
    assert(strncmp(path, "/sys/", 5) != 0);
    assert(nopened < 64);
    snprintf(opened[nopened++], sizeof(opened[0]), "%s", path);   /* a copy: callers' buffers die */
    if (!strcmp(path, "/dev/dri/card0") && card_file[0]) return open(card_file, flags);
    if (!strcmp(path, "/dev/dri/card1") && other_card_file[0]) return open(other_card_file, flags);
    if (!strcmp(path, "/dev/nvidia-rs-modeset") && ms_file[0]) return open(ms_file, flags);
    if (!strncmp(path, "/dev/", 5)) { errno = ENOENT; return -1; }
    return open(path, flags);
}
static int mock_ioctl(int fd, unsigned long op, ...);
#define ioctl mock_ioctl
#define main desktop_smoke_main
#define open guarded_open
#include "tools/desktop_drm_smoke.c"
#undef main
#undef open

static int ioctl_count, nvkms_calls;
static uint32_t dev_gpu_id = 7;
static const char *drv_name = "nvidia-drm";
static int all_disconnected, active_encoder, grow_modes = 1, both_connected, dev_info_fail, nvkms_cmd4_seen;
static uint32_t atomic_plane;
static int mock_ioctl(int fd, unsigned long op, ...) {
    va_list ap;
    va_start(ap, op);
    void *arg = va_arg(ap, void *);
    va_end(ap);
    (void)fd;
    ioctl_count++;
    if (op == DRM_IOCTL_VERSION) {
        struct drm_version *q = arg;
        size_t n = strlen(drv_name);
        if (q->name) memcpy(q->name, drv_name, n < q->name_len ? n : q->name_len);
        q->name_len = n;
    } else if (op == DRM_IOCTL_MODE_GETRESOURCES) {
        struct drm_mode_card_res *q = arg;
        uint32_t crtcs[] = {41, 79}, conns[] = {23, 55};
        if (q->count_crtcs >= 2 && q->crtc_id_ptr) memcpy((void *)(uintptr_t)q->crtc_id_ptr, crtcs, sizeof(crtcs));
        if (q->count_connectors >= 2 && q->connector_id_ptr) memcpy((void *)(uintptr_t)q->connector_id_ptr, conns, sizeof(conns));
        q->count_crtcs = q->count_connectors = 2; q->count_encoders = 1;
    } else if (op == DRM_IOCTL_MODE_GETCONNECTOR) {
        struct drm_mode_get_connector *q = arg;
        int connected = (q->connector_id == 55 || (both_connected && q->connector_id == 23)) && !all_disconnected;
        q->connection = connected ? 1 : 2;
        q->connector_type = DRM_MODE_CONNECTOR_DisplayPort; q->connector_type_id = (both_connected && q->connector_id == 55) ? 2 : 1;
        if (connected && q->count_modes >= 80 && q->modes_ptr) {
            struct drm_mode_modeinfo *m = (void *)(uintptr_t)q->modes_ptr;
            m[0].hdisplay = 1920; m[0].vdisplay = 1080;
        }
        if (connected && q->count_encoders && q->encoders_ptr)
            *(uint32_t *)(uintptr_t)q->encoders_ptr = 81;
        if (connected && !q->modes_ptr && grow_modes) {
            q->count_modes = 65;
            grow_modes = 0;
        } else {
            q->count_modes = connected ? 80 : 0;
        }
        q->count_encoders = connected;
        q->encoder_id = connected && active_encoder ? 81 : 0;
    } else if (op == DRM_IOCTL_MODE_GETENCODER) {
        struct drm_mode_get_encoder *q = arg;
        assert(q->encoder_id == 81);
        q->possible_crtcs = active_encoder ? 3 : 2; q->crtc_id = active_encoder ? 79 : 0;
    } else if (op == DRM_IOCTL_MODE_GETPLANERESOURCES) {
        struct drm_mode_get_plane_res *q = arg;
        uint32_t planes[] = {21, 33};
        if (q->count_planes >= 2 && q->plane_id_ptr) memcpy((void *)(uintptr_t)q->plane_id_ptr, planes, sizeof(planes));
        q->count_planes = 2;
    } else if (op == DRM_IOCTL_MODE_GETPLANE) {
        struct drm_mode_get_plane *q = arg;
        q->possible_crtcs = q->plane_id == 33 ? 2 : 1;
    } else if (op == DRM_IOCTL_MODE_OBJ_GETPROPERTIES) {
        struct drm_mode_obj_get_properties *q = arg;
        if (q->obj_type == DRM_MODE_OBJECT_CRTC) {
            if (q->count_props >= 1 && q->props_ptr) {
                *(uint32_t *)(uintptr_t)q->props_ptr = 300;
                *(uint64_t *)(uintptr_t)q->prop_values_ptr = 0;
            }
            q->count_props = 1;
            return 0;
        }
        if (q->obj_type != DRM_MODE_OBJECT_PLANE) { q->count_props = 0; return 0; }
        if (q->count_props >= 1 && q->props_ptr) {
            *(uint32_t *)(uintptr_t)q->props_ptr = q->obj_id + 100;
            *(uint64_t *)(uintptr_t)q->prop_values_ptr = DRM_PLANE_TYPE_PRIMARY;
        }
        q->count_props = 1;
    } else if (op == DRM_IOCTL_MODE_GETPROPERTY) {
        struct drm_mode_get_property *q = arg;
        if (q->prop_id == 300) {
            strcpy(q->name, "ACTIVE");
            return 0;
        }
        strcpy(q->name, "type");
        atomic_plane = q->prop_id - 100;
    } else if (op == DRM_IOCTL_NVIDIA_GET_DEV_INFO) {
        struct drm_nvidia_get_dev_info_params *q = arg;
        if (dev_info_fail) return -1;
        q->gpu_id = dev_gpu_id; q->supports_alloc = q->supports_sync_fd = q->supports_semsurf = 1;
    } else if (op == NVKMS_IOCTL_IOWR) {
        nvkms_calls++;
        struct nv_rs_nvkms_ioctl_params *q = arg;
        uint8_t *b = (uint8_t *)(uintptr_t)q->address;
        uint32_t h;
        memcpy(&h, b + 8, 4);          /* connector handle (cmd 3) or display ID (cmd 6) */
        if (q->cmd == 0) {             /* ALLOC_DEVICE: status 0, device 1, 1 head, 1 disp, disp handle 1 */
            uint32_t v[5] = {0, 1, 1, 1, 1};
            memcpy(b + 624, &v[0], 4); memcpy(b + 628, &v[1], 4); memcpy(b + 636, &v[2], 4);
            memcpy(b + 640, &v[3], 4); memcpy(b + 644, &v[4], 4);
        } else if (q->cmd == 1) {      /* FREE_DEVICE */
        } else if (q->cmd == 2) {      /* QUERY_DISP: displays 0x100..0x3ff valid, 3 connectors, first handle 1 */
            uint32_t valid = 0x3ff, n = 3, c = 1;
            memcpy(b + 8, &valid, 4); memcpy(b + 24, &n, 4); memcpy(b + 28, &c, 4);
        } else if (q->cmd == 3) {      /* a DP connector: isDP=1, type DP (0), signal format DP (3) */
            uint32_t dpy = 0x100 + h, sf = 3; memcpy(b + 12, &dpy, 4); b[16] = 1; memcpy(b + 32, &sf, 4);
        }
        else if (q->cmd == 4) { b[12] = 1; nvkms_cmd4_seen = 1; }
        else if (q->cmd == 6) b[0x818 + 0x084] = (h == 0x101 || h == 0x103);   /* handles 1 and 3 are connected */
        else return -1;                /* the sequence past the display-ID check is not simulated */
    } else {
        errno = ENOTTY;               /* DRM permission ioctls and the rest are not simulated */
        return -1;
    }
    return 0;
}

int main(void) {
    for (active_encoder = 0; active_encoder < 2; active_encoder++) {
        struct smoke_result result = {0};
        assert(check_resources_and_connector(-1, &result, NULL));
        assert(result.resources && result.connector && result.count_modes == 80);
        assert(result.first_connector_id == 55 && result.first_crtc_id == 79);
        assert(result.first_mode.hdisplay == 1920);
        atomic_plane = 0;
        (void)check_atomic_modeset_vblank(-1, &result);
        assert(atomic_plane == 33);
    }
    /* connector filter: matching name selects 55, a non-matching name selects nothing */
    {
        struct smoke_result named = {0}, other = {0};
        grow_modes = 1;
        assert(check_resources_and_connector(-1, &named, "DP-1") && named.first_connector_id == 55);
        assert(!strcmp(named.connector_name, "DP-1"));
        grow_modes = 1;
        assert(!check_resources_and_connector(-1, &other, "HDMI-A-1") && !other.connector);
    }
    /* both ports connected as DisplayPort (type IDs 1 and 2, connectors 23 and 55): the name decides, not the order */
    {
        struct smoke_result first = {0}, dp1 = {0}, dp2 = {0}, dp3 = {0};
        both_connected = 1;
        grow_modes = 1;
        assert(check_resources_and_connector(-1, &first, NULL) && first.first_connector_id == 23);
        grow_modes = 1;
        assert(check_resources_and_connector(-1, &dp1, "DP-1") && dp1.first_connector_id == 23 && !strcmp(dp1.connector_name, "DP-1"));
        grow_modes = 1;
        assert(check_resources_and_connector(-1, &dp2, "DP-2") && dp2.first_connector_id == 55 && !strcmp(dp2.connector_name, "DP-2"));
        grow_modes = 1;
        assert(!check_resources_and_connector(-1, &dp3, "DP-3") && !dp3.connector);
        both_connected = 0;
        grow_modes = 1;
    }
    assert(nvkms_first_connected_conn(3, 1, 1, 3) == 1);
    /* the live NVKMS gate */
    {
        struct smoke_result g = {0};
        char tmpl[] = "./ms-XXXXXX", root[] = "./pci-XXXXXX", p[256];
        int mfd = mkstemp(tmpl);
        assert(mfd >= 0); close(mfd);
        dev_info_fail = 1;
        assert(!check_dev_info(-1, &g) && !g.gpu_id_known);
        dev_info_fail = 0;
        assert(check_dev_info(-1, &g) && g.gpu_id_known && g.gpu_id == 7);
        {
            struct smoke_result t = {0};
            t.open_drm = 1; t.gpu_id_known = 1; t.gpu_id = 7;
            /* exactly two pairs run: real GPU (known, nonzero id) with one function, virtual device with none */
            assert(live_nvkms_refusal(&t, 0, 1) == NULL);             /* real + 1 */
            assert(live_nvkms_refusal(&t, 0, 0) != NULL);             /* real + 0: a GPU the census did not see */
            assert(live_nvkms_refusal(&t, 0, 2) != NULL);             /* real + 2 */
            assert(live_nvkms_refusal(&t, 0, -1) != NULL);            /* census error */
            assert(live_nvkms_refusal(&t, 1, 1) != NULL);             /* named card, connector or node */
            t.gpu_id = 0;
            assert(virtual_device(&t));
            assert(live_nvkms_refusal(&t, 0, 0) == NULL);             /* virtual + 0 */
            assert(live_nvkms_refusal(&t, 0, 1) != NULL);             /* virtual + 1: a real GPU may be NVKMS device 0 */
            assert(live_nvkms_refusal(&t, 0, 2) != NULL);
            assert(live_nvkms_refusal(&t, 0, -1) != NULL);
            assert(live_nvkms_refusal(&t, 1, 0) != NULL);
            t.gpu_id_known = 0;                                        /* GET_DEV_INFO failed: unknown, never virtual */
            assert(!virtual_device(&t));
            assert(live_nvkms_refusal(&t, 0, 0) != NULL && live_nvkms_refusal(&t, 0, 1) != NULL);
            t.gpu_id_known = 1; t.gpu_id = 7; t.open_drm = 0;
            assert(live_nvkms_refusal(&t, 0, 1) != NULL);             /* the DRM node was not opened */
        }
        assert(smoke_exit_code(1, 1, 0) == 0 && smoke_exit_code(0, 1, 1) == 3);
        assert(smoke_exit_code(0, 1, 0) == 1 && smoke_exit_code(0, 0, 1) == 1);
        /* PCI census: NVIDIA display-class functions only; any read error is -1 */
        assert(mkdtemp(root));
        {
            const char *devs[][3] = {{"0000:01:00.0", "0x10de", "0x030000"}, {"0000:01:00.1", "0x10de", "0x040300"},
                                     {"0000:02:00.0", "0x1002", "0x030000"}};
            for (int k = 0; k < 3; k++) {
                FILE *f;
                snprintf(p, sizeof(p), "%s/%s", root, devs[k][0]); mkdir(p, 0700);
                snprintf(p, sizeof(p), "%s/%s/vendor", root, devs[k][0]);
                f = fopen(p, "w"); assert(f); fputs(devs[k][1], f); fclose(f);
                snprintf(p, sizeof(p), "%s/%s/class", root, devs[k][0]);
                f = fopen(p, "w"); assert(f); fputs(devs[k][2], f); fclose(f);
            }
            assert(count_nvidia_display_functions(root) == 1);
            assert(count_nvidia_display_functions("/nonexistent/pci") == -1);
            snprintf(p, sizeof(p), "%s/0000:03:00.0", root); mkdir(p, 0700);   /* a device without a vendor file */
            assert(count_nvidia_display_functions(root) == -1);
            snprintf(p, sizeof(p), "%s/0000:03:00.0/vendor", root);
            { FILE *f = fopen(p, "w"); assert(f); fputs("0x10de", f); fclose(f); }
            assert(count_nvidia_display_functions(root) == -1);               /* NVIDIA without a class file */
            snprintf(p, sizeof(p), "%s/0000:03:00.0/class", root);
            { FILE *f = fopen(p, "w"); assert(f); fputs("0x038000", f); fclose(f); }
            assert(count_nvidia_display_functions(root) == 2);                /* display controller (other) counts */
            { FILE *f = fopen(p, "w"); assert(f); fputs("0x030200", f); fclose(f); }
            assert(count_nvidia_display_functions(root) == 2);                /* 3D controller (V100, many dGPUs) counts */
            { FILE *f = fopen(p, "w"); assert(f); fputs("junk", f); fclose(f); }
            assert(count_nvidia_display_functions(root) == -1);
            { FILE *f = fopen(p, "w"); assert(f); fputs("0x038000", f); fclose(f); }
        }
        /* main(): which nodes each kind of run opens. Device paths are redirected to temporary files. */
        {
            char one[] = "./pci1-XXXXXX";
            char cardt[] = "./card-XXXXXX", cardu[] = "./cardu-XXXXXX", mst[] = "./mst-XXXXXX";
            char *bare[] = {"smoke"};
            char *named[] = {"smoke", "--card", "/dev/dri/card1"};
            char *conn[] = {"smoke", "--connector", "DP-2"};
            char *pos[] = {"smoke", "/dev/dri/card0", "/dev/nvidia-rs-modeset"};
            char *pos1[] = {"smoke", "/dev/dri/card1"};
            char *card_eq[] = {"smoke", "--card=/dev/dri/card1"};
            char *conn_eq[] = {"smoke", "--connector=DP-2"};
            char *blank_pos[] = {"smoke", ""};
            int fdt;
            assert(mkdtemp(one));
            snprintf(p, sizeof(p), "%s/0000:01:00.0", one); mkdir(p, 0700);
            snprintf(p, sizeof(p), "%s/0000:01:00.0/vendor", one);
            { FILE *f = fopen(p, "w"); assert(f); fputs("0x10de", f); fclose(f); }
            snprintf(p, sizeof(p), "%s/0000:01:00.0/class", one);
            { FILE *f = fopen(p, "w"); assert(f); fputs("0x030000", f); fclose(f); }
            fdt = mkstemp(cardt); assert(fdt >= 0); close(fdt);
            fdt = mkstemp(cardu); assert(fdt >= 0); close(fdt);
            fdt = mkstemp(mst); assert(fdt >= 0); close(fdt);
            snprintf(card_file, sizeof(card_file), "%s", cardt);
            snprintf(other_card_file, sizeof(other_card_file), "%s", cardu);
            snprintf(ms_file, sizeof(ms_file), "%s", mst);
            freopen("smoke.out", "w", stdout);
#define RUN(av, n) (nopened = ioctl_count = nvkms_calls = 0, desktop_smoke_main(n, av))
#define OPENED(path) ({ int c_ = 0; for (int k_ = 0; k_ < nopened; k_++) c_ += !strcmp(opened[k_], path); c_; })
            pci_devices_root = one;
#define NVKMS_OPENS() (OPENED("/dev/nvidia-rs-modeset") + OPENED("/dev/nvidia-modeset"))
            /* good bare run (real GPU, one function): the card and the NVKMS node */
            RUN(bare, 1);
            assert(OPENED("/dev/dri/card0") >= 1 && OPENED("/dev/nvidia-rs-modeset") >= 1 && nvkms_calls > 0);
            /* virtual device (gpu_id 0): runs with no PCI function, is refused with one */
            dev_gpu_id = 0;
            { char empty[] = "./pci0-XXXXXX"; assert(mkdtemp(empty)); pci_devices_root = empty;
              RUN(bare, 1); assert(nvkms_calls > 0);
              pci_devices_root = one; RUN(bare, 1); assert(NVKMS_OPENS() == 0 && nvkms_calls == 0); }
            dev_gpu_id = 7;
            pci_devices_root = one;
            /* NVKMS node lost: the stock node is tried as before (candidate order), but no permission check and no
             * open of an empty path follow */
            { char save[64]; snprintf(save, sizeof(save), "%s", ms_file); ms_file[0] = 0;
              RUN(bare, 1);
              assert(OPENED("/dev/nvidia-rs-modeset") == 1 && OPENED("/dev/nvidia-modeset") == 1 && nvkms_calls == 0 && OPENED("") == 0);
              snprintf(ms_file, sizeof(ms_file), "%s", save); }
            /* foreign driver (an AMD/Intel node answers the private ioctls too): the node is opened, one ioctl, exit 1 */
            drv_name = "amdgpu";
            assert(RUN(bare, 1) == 1);
            assert(ioctl_count == 1 && nvkms_calls == 0 && NVKMS_OPENS() == 0 && nopened == 1);
            drv_name = "nvidia-drm";
            /* every way to name a card, connector or node: DRM checks only, no NVKMS node, never exit 0 */
            RUN(named, 3); assert(OPENED("/dev/dri/card1") >= 1 && OPENED("/dev/dri/card0") == 0);
            assert(NVKMS_OPENS() == 0 && nvkms_calls == 0);
            RUN(card_eq, 2); assert(OPENED("/dev/dri/card1") >= 1 && NVKMS_OPENS() == 0 && nvkms_calls == 0);
            RUN(conn, 3); assert(NVKMS_OPENS() == 0 && nvkms_calls == 0);
            RUN(conn_eq, 2); assert(NVKMS_OPENS() == 0 && nvkms_calls == 0);
            RUN(pos1, 2); assert(OPENED("/dev/dri/card1") >= 1 && NVKMS_OPENS() == 0 && nvkms_calls == 0);
            assert(RUN(pos, 3) != 0); assert(NVKMS_OPENS() == 0 && nvkms_calls == 0);
            RUN(blank_pos, 2); assert(NVKMS_OPENS() == 0 && nvkms_calls == 0);   /* an empty positional still names a node */
            /* census failure and two GPUs: no NVKMS node */
            pci_devices_root = "/nonexistent/pci";
            RUN(bare, 1); assert(NVKMS_OPENS() == 0 && nvkms_calls == 0);
            pci_devices_root = root;                                  /* two NVIDIA display functions */
            RUN(bare, 1); assert(NVKMS_OPENS() == 0 && nvkms_calls == 0);
            pci_devices_root = one;
            /* the card cannot be opened: nothing else is */
            card_file[0] = 0;
            assert(RUN(bare, 1) == 1 && nopened == 1 && ioctl_count == 0 && nvkms_calls == 0);
            snprintf(card_file, sizeof(card_file), "%s", cardt);
            /* the GET_DEV_INFO ioctl fails: no NVKMS node */
            dev_info_fail = 1; RUN(bare, 1); dev_info_fail = 0;
            assert(NVKMS_OPENS() == 0 && nvkms_calls == 0);
            /* run_live_part itself: refusal is final, a missing NVKMS node skips the permission check */
            {
                struct smoke_result m;
                memset(&m, 0, sizeof(m));
                m.open_drm = 1; m.gpu_id_known = 1; m.gpu_id = 7; m.dpy_id = 0x103; m.dpy_conn_roundtrip = 1;
                nopened = nvkms_calls = 0;
                run_live_part(-1, tmpl, 1, 1, &m);
                assert(nopened == 0 && nvkms_calls == 0 && !m.modeset_path[0]);
                nopened = 0; m.modeset_path[0] = 0;
                run_live_part(-1, "./no-such-ms-node", 0, 1, &m);   /* NVKMS node cannot be opened */
                assert(nvkms_calls == 0 && !m.modeset_path[0] && !m.drm_permissions && OPENED("") == 0 && nopened == 1);
                run_live_part(-1, tmpl, 0, 1, &m);
                assert(nvkms_calls > 0 && !strcmp(m.modeset_path, tmpl));
            }
#undef RUN
#undef OPENED
        }
        unlink(tmpl);
    }
    assert(check_drm_permissions(-1, "/nonexistent", 0) == 0);    /* never a guessed display ID */
    all_disconnected = 1;
    struct smoke_result empty = {0};
    assert(!check_resources_and_connector(-1, &empty, NULL));
    assert(empty.resources && !empty.connector && empty.first_crtc_id == 41);
}
'''


class DesktopOutputRouteTests(unittest.TestCase):
    def test_selects_connected_encoder_crtc_and_primary_plane(self):
        with tempfile.TemporaryDirectory() as tmp:
            probe = Path(tmp) / "probe"
            subprocess.run([*cc_cmd(), "-UNDEBUG", "-Wall", "-Wextra", "-Werror", "-x", "c", "-", "-o", str(probe)],
                           input=FIXTURE, text=True, cwd=ROOT, check=True, timeout=60)
            run_probe(probe, "desktop_output_route", cwd=tmp, capture_output=True, text=True)

    def test_evo_eopnotsupp_and_physical_notify_vblank_scanout(self):
        evo_fixture = r'''
#include <assert.h>
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <stdarg.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/ioctl.h>
#include <unistd.h>

static int evo_open(const char *path, int flags, ...);
static int evo_ioctl(int fd, unsigned long op, ...);
static int evo_poll(struct pollfd *fds, nfds_t nfds, int timeout);
static ssize_t evo_read(int fd, void *buf, size_t count);

#define open evo_open
#define ioctl evo_ioctl
#define poll evo_poll
#define read evo_read
#define main desktop_smoke_main
#include "tools/desktop_drm_smoke.c"
#undef open
#undef ioctl
#undef poll
#undef read
#undef main

static int ms_open_seq, next_ev_fd = -1, last_nvkms_cmd = -1;
static uint32_t crtc_hw_head, other_active_heads; /* head behind CRTC 42; heads other CRTCs keep scanning out */
static int mock_drm_fd = 900;
static uint32_t g_gpu_id = 7, g_page_kind = 0xfe, g_page_gen = 0;
static int scanout_active, atomic_enable_cnt, atomic_disable_cnt;
static int blob_cnt, fb_cnt, dumb_cnt, pending_flip, nvkms_cmd59_head = -1;
static int delivered_head = -1;
static uint64_t pending_cookie;
static uint32_t pending_crtc;
static int drop_enable_flip;
static uint32_t evo_unsupported_cmd = 10;

static int evo_open(const char *path, int flags, ...) {
    (void)flags;
    if (!strcmp(path, "./mock-ms")) {
        return 1000 + ms_open_seq++;
    }
    errno = ENOENT;
    return -1;
}

static int evo_poll(struct pollfd *fds, nfds_t nfds, int timeout) {
    (void)timeout;
    for (nfds_t i = 0; i < nfds; i++) {
        if ((fds[i].fd == mock_drm_fd && pending_flip) || fds[i].fd == next_ev_fd) {
            if (fds[i].fd == next_ev_fd) delivered_head = nvkms_cmd59_head;
            fds[i].revents = POLLIN;
            return 1;
        }
    }
    return 0;
}

static ssize_t evo_read(int fd, void *buf, size_t count) {
    if (fd == mock_drm_fd && pending_flip && count >= sizeof(struct drm_event_vblank)) {
        struct drm_event_vblank ev;
        memset(&ev, 0, sizeof(ev));
        ev.base.type = DRM_EVENT_FLIP_COMPLETE;
        ev.base.length = sizeof(ev);
        ev.user_data = pending_cookie;
        ev.crtc_id = pending_crtc;
        memcpy(buf, &ev, sizeof(ev));
        pending_flip = 0;
        return (ssize_t)sizeof(ev);
    }
    errno = EAGAIN;
    return -1;
}

static int evo_ioctl(int fd, unsigned long op, ...) {
    va_list ap;
    va_start(ap, op);
    void *arg = va_arg(ap, void *);
    va_end(ap);

    if (op == DRM_IOCTL_NVIDIA_GET_DEV_INFO) {
        struct drm_nvidia_get_dev_info_params *q = arg;
        q->gpu_id = g_gpu_id;
        q->generic_page_kind = g_page_kind;
        q->page_kind_generation = g_page_gen;
        q->supports_alloc = q->supports_sync_fd = q->supports_semsurf = 1;
        return 0;
    }
    if (op == DRM_IOCTL_MODE_GETPLANERESOURCES) {
        struct drm_mode_get_plane_res *q = arg;
        if (q->count_planes >= 1 && q->plane_id_ptr) *(uint32_t *)(uintptr_t)q->plane_id_ptr = 33;
        q->count_planes = 1;
        return 0;
    }
    if (op == DRM_IOCTL_MODE_GETPLANE) {
        struct drm_mode_get_plane *q = arg;
        q->possible_crtcs = 0xf;
        return 0;
    }
    if (op == DRM_IOCTL_MODE_OBJ_GETPROPERTIES) {
        struct drm_mode_obj_get_properties *q = arg;
        if (q->obj_type == DRM_MODE_OBJECT_PLANE) {
            uint32_t pids[11] = {100,101,102,103,104,105,106,107,108,109,110};
            uint64_t pvals[11] = {DRM_PLANE_TYPE_PRIMARY,0,0,0,0,0,0,0,0,0,0};
            if (q->count_props >= 11 && q->props_ptr) {
                memcpy((void *)(uintptr_t)q->props_ptr, pids, sizeof(pids));
                memcpy((void *)(uintptr_t)q->prop_values_ptr, pvals, sizeof(pvals));
            }
            q->count_props = 11;
        } else if (q->obj_type == DRM_MODE_OBJECT_CONNECTOR) {
            if (q->count_props >= 1 && q->props_ptr) {
                *(uint32_t *)(uintptr_t)q->props_ptr = 200;
                *(uint64_t *)(uintptr_t)q->prop_values_ptr = 0;
            }
            q->count_props = 1;
        } else if (q->obj_type == DRM_MODE_OBJECT_CRTC) {
            uint32_t pids[2] = {300, 301};
            uint64_t pvals[2] = {scanout_active, 0};
            if (q->count_props >= 2 && q->props_ptr) {
                memcpy((void *)(uintptr_t)q->props_ptr, pids, sizeof(pids));
                memcpy((void *)(uintptr_t)q->prop_values_ptr, pvals, sizeof(pvals));
            }
            q->count_props = 2;
        }
        return 0;
    }
    if (op == DRM_IOCTL_MODE_GETPROPERTY) {
        struct drm_mode_get_property *q = arg;
        const char *names[] = {"type","FB_ID","CRTC_ID","SRC_X","SRC_Y","SRC_W","SRC_H","CRTC_X","CRTC_Y","CRTC_W","CRTC_H"};
        if (q->prop_id >= 100 && q->prop_id <= 110) strcpy(q->name, names[q->prop_id - 100]);
        else if (q->prop_id == 200) strcpy(q->name, "CRTC_ID");
        else if (q->prop_id == 300) strcpy(q->name, "ACTIVE");
        else if (q->prop_id == 301) strcpy(q->name, "MODE_ID");
        return 0;
    }
    if (op == DRM_IOCTL_MODE_CREATE_DUMB) { ((struct drm_mode_create_dumb *)arg)->handle = 77; dumb_cnt++; return 0; }
    if (op == DRM_IOCTL_MODE_DESTROY_DUMB) {
        assert(dumb_cnt == 1 && ((struct drm_mode_destroy_dumb *)arg)->handle == 77);
        dumb_cnt--;
        return 0;
    }
    if (op == DRM_IOCTL_MODE_ADDFB2) { ((struct drm_mode_fb_cmd2 *)arg)->fb_id = 88; fb_cnt++; return 0; }
    if (op == DRM_IOCTL_MODE_RMFB) {
        assert(fb_cnt == 1 && *(uint32_t *)arg == 88);
        fb_cnt--;
        return 0;
    }
    if (op == DRM_IOCTL_MODE_CREATEPROPBLOB) { ((struct drm_mode_create_blob *)arg)->blob_id = 99; blob_cnt++; return 0; }
    if (op == DRM_IOCTL_MODE_DESTROYPROPBLOB) {
        assert(blob_cnt == 1 && ((struct drm_mode_destroy_blob *)arg)->blob_id == 99);
        blob_cnt--;
        return 0;
    }
    if (op == DRM_IOCTL_MODE_ATOMIC) {
        struct drm_mode_atomic *q = arg;
        uint64_t *vals = (uint64_t *)(uintptr_t)q->prop_values_ptr;
        const uint32_t objects[] = {55, 42, 33}, counts[] = {1, 2, 10};
        const uint32_t props[] = {200, 300, 301, 101, 102, 103, 104, 105, 106, 107, 108, 109, 110};
        const uint32_t *ids = (const uint32_t *)(uintptr_t)q->objs_ptr;
        assert(q->flags == (DRM_MODE_ATOMIC_ALLOW_MODESET | DRM_MODE_PAGE_FLIP_EVENT));
        assert(q->count_objs == 3 && !memcmp(ids, objects, sizeof(objects)));
        assert(!memcmp((void *)(uintptr_t)q->count_props_ptr, counts, sizeof(counts)));
        assert(!memcmp((void *)(uintptr_t)q->props_ptr, props, sizeof(props)));
        assert(vals[1] <= 1 && vals[1] != (uint64_t)scanout_active);
        assert(vals[0] == (vals[1] ? ids[1] : 0) && vals[4] == vals[0]);
        assert(vals[2] == (vals[1] ? 99 : 0) && vals[3] == (vals[1] ? 88 : 0));
        assert(blob_cnt == 1 && fb_cnt == 1);
        scanout_active = (int)vals[1];
        if (scanout_active) atomic_enable_cnt++;
        else atomic_disable_cnt++;
        if (!(drop_enable_flip && scanout_active)) {
            pending_crtc = ids[1];
            pending_flip = 1;
            pending_cookie = q->user_data;
        }
        return 0;
    }
    if (op == DRM_IOCTL_NVIDIA_GEM_ALLOC_NVKMS_MEMORY) {
        ((struct drm_nvidia_gem_alloc_nvkms_memory_params *)arg)->handle = 55;
        return 0;
    }
    if (op == DRM_IOCTL_PRIME_HANDLE_TO_FD) {
        ((struct drm_prime_handle *)arg)->fd = 901;
        return 0;
    }
    if (op == NVKMS_IOCTL_IOWR) {
        struct nv_rs_nvkms_ioctl_params *q = arg;
        uint8_t *b = (uint8_t *)(uintptr_t)q->address;
        uint32_t dev_in = 0, cmd_head = 0;
        memcpy(&dev_in, b, 4);
        last_nvkms_cmd = (int)q->cmd;
        /* Non-owner fd (1001) gets EPERM on owner-only ops */
        if (fd == 1001 && (q->cmd == 9 || q->cmd == 11 || q->cmd == 15 || q->cmd == 40)) {
            errno = EPERM;
            return -1;
        }
        switch (q->cmd) {
        case 0: {
            uint32_t v[5] = {0, (fd == 1000) ? 1u : 2u, 4u, 1u, 10u};
            memcpy(b + 624, &v[0], 4); memcpy(b + 628, &v[1], 4); memcpy(b + 636, &v[2], 4);
            memcpy(b + 640, &v[3], 4); memcpy(b + 644, &v[4], 4);
            return 0;
        }
        case 1: return 0;
        case 2: {
            uint32_t valid = 1u, n = 1u, c = 1u;
            memcpy(b + 8, &valid, 4); memcpy(b + 24, &n, 4); memcpy(b + 28, &c, 4);
            return 0;
        }
        case 3: { uint32_t dpy = 1u, sf = 1u; memcpy(b + 12, &dpy, 4); memcpy(b + 32, &sf, 4); return 0; }
        case 4: b[12] = 1; return 0;
        case 5: { uint32_t c = 1u; memcpy(b + 12, &c, 4); return 0; }
        case 6: {
            uint32_t max_pclk = 148500u;
            uint16_t edid_sz = 128u;
            b[0x818 + 0x084] = 1;
            b[0x818 + 0x0d0] = 1;
            memcpy(b + 0x818 + 0x080, &max_pclk, 4);
            memcpy(b + 0x818 + 0x0ce, &edid_sz, 2);
            return 0;
        }
        case 7: {
            uint32_t idx = 0; memcpy(&idx, b + 188, 4);
            if (idx == 99) { b[0xd0] = 1; b[0xd1] = 0; }
            else {
                uint16_t w = 1920, h = (uint16_t)(1080 + idx);
                b[0xd0] = 0; b[0xd1] = 1;
                memcpy(b + 0xd0 + 8 + 12, &w, 2); memcpy(b + 0xd0 + 8 + 22, &h, 2);
            }
            return 0;
        }
        case 8: b[0x120] = 1; return 0;
        case 9: case 15: case 22: case 25: case 35: case 36: case 50: case 54:
            errno = ENODEV; return -1;
        case 10: case 12: case 14: case 37:
            if (q->cmd == evo_unsupported_cmd) {
                errno = EOPNOTSUPP; return -1;
            }
            if (q->cmd == 14)
                memset(b + 20, 0, 16); /* idle reply: no head busy */
            return 0;
        case 11: case 44:
            errno = EOPNOTSUPP; return -1;
        case 13:
            errno = ENODEV; return -1;
        case 17: { uint32_t s = 11; memcpy(b + 144, &s, 4); return 0; }
        case 20: { uint32_t d = 2, s = 12; memcpy(b + 4, &d, 4); memcpy(b + 8, &s, 4); return 0; }
        case 24: { uint32_t vt = 3; int64_t mn = -1024, mx = 1023;
            b[16] = 1; b[17] = 1; memcpy(b + 20, &vt, 4); memcpy(b + 24, &mn, 8); memcpy(b + 32, &mx, 8); return 0; }
        case 41: { uint32_t d = 2, pt = 2; memcpy(b + 4, &d, 4); memcpy(b + 8, &pt, 4); b[12] = 0x03; return 0; }
        case 46: { uint32_t sg = 21; memcpy(b + 36, &sg, 4); return 0; }
        case 52: { uint32_t d = 2, sg = 22; memcpy(b + 4, &d, 4); memcpy(b + 8, &sg, 4); return 0; }
        case 55: { uint32_t ms = 2; memcpy(b + 12, &ms, 4); return 0; }
        case 48: case 49: case 56: case 57: case 58: case 60: case 61: case 62:
            errno = EINVAL; return -1;
        case 65: errno = EPERM; return -1;
        case 59: {
            /* Accepted on every head; only a head that scans out delivers the event. */
            uint32_t active = other_active_heads | (scanout_active ? 1u << crtc_hw_head : 0);
            int ev_fd;
            memcpy(&cmd_head, b + 8, 4);
            memcpy(&ev_fd, b + 12, 4);
            assert(cmd_head < 4);
            nvkms_cmd59_head = (int)cmd_head;
            next_ev_fd = (active & (1u << cmd_head)) ? ev_fd : -1;
            return 0;
        }
        default: return 0;
        }
    }
    return 0;
}

int main(void) {
    struct smoke_result r;

    /* 1. EVO physical GPU: each of cmds 10/12/14/37 may be the lone -EOPNOTSUPP and must still pass.
     * Scanout is enabled around cmd 59 on the selected CRTC. Its DRM index never equals its hardware head here,
     * and other heads may scan out. Borrow an active CRTC only when its head is unambiguous. */
    static const uint32_t evo_cmds[] = {10, 12, 14, 37};
    size_t k;
    {
        for (k = 0; k < sizeof(evo_cmds) / sizeof(evo_cmds[0]); k++) {
            evo_unsupported_cmd = evo_cmds[k];
            crtc_hw_head = (uint32_t)k;
            scanout_active = k == 1;
            other_active_heads = k == 1 ? 0 : 1u << ((k + 2) % 4);
            ms_open_seq = 0; next_ev_fd = -1; nvkms_cmd59_head = delivered_head = -1;
            atomic_enable_cnt = atomic_disable_cnt = 0;
            memset(&r, 0, sizeof(r));
            r.first_crtc_id = 42; r.crtc_mask = 1u << ((k + 1) % 4); r.first_connector_id = 55;
            r.first_mode.hdisplay = 1920; r.first_mode.vdisplay = 1080;
            assert(check_dev_info(mock_drm_fd, &r) == 1);
            assert(evo_page_kind(&r) == 1);
            assert(check_modeset_ioctl("./mock-ms", mock_drm_fd, &r) == 1);
            assert(delivered_head == (int)crtc_hw_head);
            if (k == 1) assert(nvkms_cmd59_head == 3);
            assert(atomic_enable_cnt == (k != 1) && atomic_disable_cnt == (k != 1));
            assert(scanout_active == (k == 1));
            if (k == 1) {
                assert(!check_atomic_modeset_vblank(mock_drm_fd, &r));
                other_active_heads = 1u << 3;
                delivered_head = -1;
                ms_open_seq = 0;
                assert(!check_modeset_ioctl("./mock-ms", mock_drm_fd, &r));
                assert(last_nvkms_cmd == 59 && scanout_active);
                assert(delivered_head == 3); /* Both heads delivered, so attribution is inconclusive. */
                assert(!atomic_enable_cnt && !atomic_disable_cnt);
            }
            assert(blob_cnt == 0 && fb_cnt == 0 && dumb_cnt == 0);
        }

        /* A selected CRTC whose head never delivers fails at cmd 59, whatever another active head does. */
        crtc_hw_head = 31; other_active_heads = 0x1;
        ms_open_seq = 0; next_ev_fd = -1;
        atomic_enable_cnt = atomic_disable_cnt = 0;
        assert(check_modeset_ioctl("./mock-ms", mock_drm_fd, &r) == 0);
        assert(last_nvkms_cmd == 59);
        assert(atomic_enable_cnt == 1 && atomic_disable_cnt == 1 && !scanout_active);
        assert(blob_cnt == 0 && fb_cnt == 0 && dumb_cnt == 0);
        crtc_hw_head = 0; other_active_heads = 0;

        /* The enable committed even though its completion event was lost. */
        struct smoke_active_crtc scanout;
        drop_enable_flip = 1;
        atomic_enable_cnt = atomic_disable_cnt = 0;
        assert(!smoke_crtc_scanout_begin(mock_drm_fd, &r, &scanout));
        assert(atomic_enable_cnt == 1 && atomic_disable_cnt == 1 && !scanout_active);
        assert(blob_cnt == 0 && fb_cnt == 0 && dumb_cnt == 0);
        drop_enable_flip = 0;
    }

    /* 2. Non-EVO physical GPU: -EOPNOTSUPP on each of these commands must still fail, and at that command: each is
     * sent at one stage only, and nothing is sent to NVKMS after a failed stage. */
    g_page_kind = 0x00; g_page_gen = 2;
    for (k = 0; k < sizeof(evo_cmds) / sizeof(evo_cmds[0]); k++) {
        evo_unsupported_cmd = evo_cmds[k];
        ms_open_seq = 0; next_ev_fd = -1; last_nvkms_cmd = -1;
        memset(&r, 0, sizeof(r));
        r.first_crtc_id = 42; r.crtc_mask = 0x2; r.first_connector_id = 55;
        r.first_mode.hdisplay = 1920; r.first_mode.vdisplay = 1080;
        assert(check_dev_info(mock_drm_fd, &r) == 1);
        assert(evo_page_kind(&r) == 0);
        assert(check_modeset_ioctl("./mock-ms", mock_drm_fd, &r) == 0);
        assert(last_nvkms_cmd == (int)evo_cmds[k]);
    }

    /* 3. Virtual GPU reporting 0xfe/0 is never treated as EVO */
    g_gpu_id = 0; g_page_kind = 0xfe; g_page_gen = 0;
    assert(check_dev_info(mock_drm_fd, &r) == 1);
    assert(evo_page_kind(&r) == 0);
    return 0;
}
'''
        with tempfile.TemporaryDirectory() as tmp:
            probe = Path(tmp) / "evo_probe"
            subprocess.run([*cc_cmd(), "-UNDEBUG", "-Wall", "-Wextra", "-Werror", "-x", "c", "-", "-o", str(probe)],
                           input=evo_fixture, text=True, cwd=ROOT, check=True, timeout=60)
            run_probe(probe, "desktop_output_route_evo", cwd=tmp, capture_output=True, text=True)


if __name__ == "__main__":
    unittest.main()
