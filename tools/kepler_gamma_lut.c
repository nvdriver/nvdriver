/* Direct DRM legacy CRTC gamma get/set helper for Kepler hardware tests.
 *
 * Usage: kepler_gamma_lut /dev/dri/card1 <gamma>
 * gamma=1.0 leaves the ramp unchanged (except endpoint rounding); gamma=2.2
 * darkens mid-tones (256-entry legacy ramps) to verify GAMMA_LUT programming.
 */
#include <math.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <fcntl.h>
#include <unistd.h>
#include <xf86drm.h>
#include <xf86drmMode.h>

int main(int argc, char **argv)
{
	const char *path = argc > 1 ? argv[1] : "/dev/dri/card1";
	double gam = argc > 2 ? atof(argv[2]) : 2.0;
	int fd = open(path, O_RDWR);
	if (fd < 0) {
		perror("open");
		return 1;
	}
	drmModeRes *res = drmModeGetResources(fd);
	if (!res) {
		perror("res");
		return 1;
	}
	printf("crtcs=%d\n", res->count_crtcs);
	for (int i = 0; i < res->count_crtcs; i++) {
		uint32_t id = res->crtcs[i];
		drmModeCrtc *crtc = drmModeGetCrtc(fd, id);
		if (!crtc)
			continue;
		printf("crtc %u fb=%u mode=%s valid=%d gamma_size=%u\n", id,
		       crtc->buffer_id,
		       crtc->mode_valid ? crtc->mode.name : "-", crtc->mode_valid,
		       crtc->gamma_size);
		if (crtc->mode_valid && crtc->gamma_size) {
			uint32_t n = crtc->gamma_size;
			uint16_t *r = calloc(n, 2), *g = calloc(n, 2), *b = calloc(n, 2);
			int gr = drmModeCrtcGetGamma(fd, id, n, r, g, b);
			printf(" getgamma=%d r0=%u rmid=%u rlast=%u\n", gr, r[0],
			       r[n / 2], r[n - 1]);
			for (uint32_t k = 0; k < n; k++) {
				double t = (double)k / (double)(n - 1);
				double v = pow(t, gam);
				uint16_t q = (uint16_t)(v * 65535.0 + 0.5);
				r[k] = g[k] = b[k] = q;
			}
			int sr = drmModeCrtcSetGamma(fd, id, n, r, g, b);
			printf(" setgamma=%d\n", sr);
			memset(r, 0, n * 2);
			memset(g, 0, n * 2);
			memset(b, 0, n * 2);
			gr = drmModeCrtcGetGamma(fd, id, n, r, g, b);
			printf(" getgamma2=%d r0=%u rmid=%u rlast=%u\n", gr, r[0],
			       r[n / 2], r[n - 1]);
			free(r);
			free(g);
			free(b);
		}
		drmModeFreeCrtc(crtc);
	}
	drmModeFreeResources(res);
	close(fd);
	return 0;
}
