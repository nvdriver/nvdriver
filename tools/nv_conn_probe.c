// SPDX-License-Identifier: MIT
/*
 * nv_conn_probe.c - dump the raw NV0073 display mask through nvidia_rs DRM ioctls.
 *
 * nvidia_rs_drm exposes DRM_IOCTL_NVIDIA_GET_CONNECTOR_ID_FOR_DPY_ID, which maps
 * a NV0073 display-id bit back to the DRM connector the driver created for it.
 * kms_query_connectors() builds exactly one connector per set bit of the
 * display_mask returned by NV0073_CMD_SYSTEM_GET_SUPPORTED, and it does not
 * filter or shrink the mask (NV_RS_KMS_MAX_CONNECTORS is 16, well above the
 * eight bits this board reports).  Probing every bit therefore reconstructs the
 * raw mask from userspace without touching the kernel or rebuilding a module.
 *
 * The ioctl handler walks the connector list directly, so it needs neither
 * DRM master nor a lease: it is safe to run as root after the display server has
 * been stopped and nvidia_rs_drm owns the card.
 *
 * Build:  gcc -O2 -Wall -Wextra -o nv_conn_probe nv_conn_probe.c
 * Run:    nv_conn_probe [--card /dev/dri/cardN]
 *
 * Output is line oriented so it can be tee'd into a report:
 *   BIT <n> dpyId=0x........ connectorId=<id> name=DP-<n> status=connected
 *   SUPPORTED_MASK=0x........
 *   SUPPORTED_BITS=0,1,...
 *   POPCOUNT=<n>
 */

#include <drm/drm.h>
#include <drm/drm_mode.h>
#include <errno.h>
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <unistd.h>

/* Mirrors kernel-open/nvidia-drm/nvidia_rs_drm.c. The ioctl number must be
 * byte-for-byte identical to the kernel's DRM_IOCTL_DEF_DRV() entry, otherwise
 * the core rejects it with ENOTTY before it ever reaches the driver. */
#ifndef DRM_NVIDIA_GET_CONNECTOR_ID_FOR_DPY_ID
#define DRM_NVIDIA_GET_CONNECTOR_ID_FOR_DPY_ID	0x11
#endif

struct drm_nvidia_get_connector_id_for_dpy_id_params {
	__u32 dpyId;
	__u32 connectorId;
};

#define DRM_IOCTL_NVIDIA_GET_CONNECTOR_ID_FOR_DPY_ID \
	DRM_IOWR(DRM_COMMAND_BASE + DRM_NVIDIA_GET_CONNECTOR_ID_FOR_DPY_ID, \
		 struct drm_nvidia_get_connector_id_for_dpy_id_params)

static const char *conn_type_name(__u32 type)
{
	switch (type) {
	case DRM_MODE_CONNECTOR_Unknown:	return "Unknown";
	case DRM_MODE_CONNECTOR_VGA:		return "VGA";
	case DRM_MODE_CONNECTOR_DVII:		return "DVI-I";
	case DRM_MODE_CONNECTOR_DVID:		return "DVI-D";
	case DRM_MODE_CONNECTOR_DVIA:		return "DVI-A";
	case DRM_MODE_CONNECTOR_Composite:	return "Composite";
	case DRM_MODE_CONNECTOR_SVIDEO:		return "SVIDEO";
	case DRM_MODE_CONNECTOR_LVDS:		return "LVDS";
	case DRM_MODE_CONNECTOR_Component:	return "Component";
	case DRM_MODE_CONNECTOR_9PinDIN:	return "DIN";
	case DRM_MODE_CONNECTOR_DisplayPort:	return "DP";
	case DRM_MODE_CONNECTOR_HDMIA:		return "HDMI-A";
	case DRM_MODE_CONNECTOR_HDMIB:		return "HDMI-B";
	case DRM_MODE_CONNECTOR_TV:		return "TV";
	case DRM_MODE_CONNECTOR_eDP:		return "eDP";
	case DRM_MODE_CONNECTOR_VIRTUAL:	return "Virtual";
	case DRM_MODE_CONNECTOR_DSI:		return "DSI";
	case DRM_MODE_CONNECTOR_DPI:		return "DPI";
	case DRM_MODE_CONNECTOR_WRITEBACK:	return "Writeback";
	case DRM_MODE_CONNECTOR_SPI:		return "SPI";
	case DRM_MODE_CONNECTOR_USB:		return "USB-C";
	default:				return NULL;
	}
}

static const char *conn_status_name(__u32 status)
{
	switch (status) {
	case 1:	return "connected";
	case 2:	return "disconnected";
	case 3:	return "unknown";
	default:return "?";
	}
}

/* Fill connector name + live status for a DRM connector id. Best effort: a
 * failure here must not stop the mask dump. */
static int connector_info(int fd, __u32 id, char *name, size_t name_len,
			  const char **status)
{
	struct drm_mode_get_connector c = { 0 };
	const char *tname;
	int ret = -1;

	c.connector_id = id;
	if (ioctl(fd, DRM_IOCTL_MODE_GETCONNECTOR, &c) < 0)
		return -1;

	if (c.count_encoders) {
		c.encoders_ptr = (uint64_t)(uintptr_t)calloc(c.count_encoders,
							    sizeof(__u32));
		if (!c.encoders_ptr)
			goto out;
	}
	if (c.count_props) {
		c.props_ptr = (uint64_t)(uintptr_t)calloc(c.count_props,
							  sizeof(__u32));
		c.prop_values_ptr = (uint64_t)(uintptr_t)calloc(c.count_props,
								sizeof(__u64));
		if (!c.props_ptr || !c.prop_values_ptr)
			goto out;
	}
	if (ioctl(fd, DRM_IOCTL_MODE_GETCONNECTOR, &c) < 0)
		goto out;

	tname = conn_type_name(c.connector_type);
	if (tname)
		snprintf(name, name_len, "%s-%u", tname, c.connector_type_id);
	else
		snprintf(name, name_len, "type-%u-%u", c.connector_type,
			 c.connector_type_id);
	*status = conn_status_name(c.connection);
	ret = 0;
out:
	free((void *)(uintptr_t)c.encoders_ptr);
	free((void *)(uintptr_t)c.props_ptr);
	free((void *)(uintptr_t)c.prop_values_ptr);
	return ret;
}

int main(int argc, char **argv)
{
	const char *card = "/dev/dri/card0";
	unsigned int bit;
	__u32 mask = 0;
	int fd, i, first_errno = 0;
	char bits[128] = "";
	size_t bits_len = 0;

	for (i = 1; i < argc; i++) {
		if (!strcmp(argv[i], "--card") && i + 1 < argc) {
			card = argv[++i];
		} else if (!strcmp(argv[i], "-h") || !strcmp(argv[i], "--help")) {
			fprintf(stderr, "usage: %s [--card /dev/dri/cardN]\n",
				argv[0]);
			return 0;
		} else {
			fprintf(stderr, "unknown argument: %s\n", argv[i]);
			return 2;
		}
	}

	fd = open(card, O_RDWR | O_CLOEXEC);
	if (fd < 0) {
		fprintf(stderr, "open %s: %s\n", card, strerror(errno));
		return 1;
	}

	printf("PROBE card=%s\n", card);

	for (bit = 0; bit < 32; bit++) {
		struct drm_nvidia_get_connector_id_for_dpy_id_params p = { 0 };
		char name[64] = "?";
		const char *status = "?";
		__u32 dpy_id = 1u << bit;

		p.dpyId = dpy_id;
		if (ioctl(fd, DRM_IOCTL_NVIDIA_GET_CONNECTOR_ID_FOR_DPY_ID,
			  &p) < 0) {
			if (first_errno == 0)
				first_errno = errno;
			continue;
		}
		first_errno = -1; /* at least one bit answered: ioctl is live */
		mask |= dpy_id;
		(void)connector_info(fd, p.connectorId, name, sizeof(name),
				     &status);
		printf("BIT %2u dpyId=0x%08x connectorId=%u name=%s status=%s\n",
		       bit, dpy_id, p.connectorId, name, status);
		if (bits_len < sizeof(bits))
			bits_len += snprintf(bits + bits_len, sizeof(bits) - bits_len,
					     "%s%u", bits_len ? "," : "", bit);
	}

	if (first_errno != -1) {
		int err = first_errno == 0 ? EINVAL : first_errno;

		close(fd);
		if (err == ENOTTY) {
			fprintf(stderr,
				"ioctl GET_CONNECTOR_ID_FOR_DPY_ID not registered on %s: "
				"is this a nvidia_rs_drm card?\n", card);
			return 3;
		}
		if (err == EOPNOTSUPP) {
			fprintf(stderr,
				"driver rejected the ioctl with EOPNOTSUPP: nvidia_rs_modeset is not ready\n");
			return 4;
		}
		fprintf(stderr, "no dpy-id matched any connector (last errno=%d %s)\n",
			err, strerror(err));
		return 5;
	}

	close(fd);
	printf("SUPPORTED_MASK=0x%08x\n", mask);
	printf("SUPPORTED_BITS=%s\n", bits);
	printf("POPCOUNT=%u\n", (unsigned int)__builtin_popcount(mask));
	return 0;
}
