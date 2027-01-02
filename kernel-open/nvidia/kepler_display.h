/* SPDX-License-Identifier: MIT */
/* What nvidia_rs.ko offers for the Kepler GK104 display: the Rust calls behind
 * it and the auxiliary device nvidia_rs_kepler_drm.ko binds to. */
#ifndef NV_RS_KEPLER_DISPLAY_H
#define NV_RS_KEPLER_DISPLAY_H

#if defined(__KERNEL__) && defined(KBUILD_MODNAME)
#include <linux/auxiliary_bus.h>
#include <linux/build_bug.h>
#include <linux/types.h>
#else
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#ifndef _Static_assert
#define static_assert _Static_assert
#endif
#endif

#define NV_RS_KEPLER_AUX_NAME "kepler_disp"
#define NV_RS_KEPLER_OUTPUT_DP 0
#define NV_RS_KEPLER_OUTPUT_DVI 1

#if defined(__KERNEL__) && defined(KBUILD_MODNAME)
struct nv_rs_kepler_aux {
    struct auxiliary_device adev;
    u32 gpu_id;
};
#endif

/* What a mode switch did. Stages count from 1; the lane status, scan lines and
 * core channel pointers are sampled once the picture is up. */
struct nv_rs_kepler_modeset_result {
    u32 stage, status;
    u32 channel_method, channel_data, channel_code;
    u32 sor, link, aux_port;
    u32 width, height, pixel_khz;
    u32 lanes, link_bw;
    u32 off_stage, off_status;
    u32 lane_status, line_first, line_second, core_get, core_put;
};
static_assert(sizeof(struct nv_rs_kepler_modeset_result) == 80);

struct nv_rs_kepler_monitor {
    u32 width, height, pixel_khz;
    u8 edid[128];
};
static_assert(sizeof(struct nv_rs_kepler_monitor) == 140);

/* From the next nv_rs_kepler_init_display on: whether screen copies may go through BAR1. */
void nv_rs_kepler_display_set_bar1_copy(bool enabled);
int nv_rs_kepler_display_set_rom(u32 gpu_id, const u8 *rom, size_t len);
/* Brings up the display of `gpu_id` on its PCI lease, which must stay valid until nv_rs_kepler_fini_display
 * has returned other than -16. Any out pointer may be NULL. */
int nv_rs_kepler_init_display(u32 gpu_id, void *lease, u32 *out_conns, u32 *out_connected_mask,
                              u32 *out_edid_len);
int nv_rs_kepler_fini_display(u32 gpu_id);
/* Last-resort release when bounded fini retries stay -16 during PCI remove: unmaps WC and
 * resets all display statics without issuing further register accesses. */
int nv_rs_kepler_abandon_display(u32 gpu_id);
/* kind: which output, NV_RS_KEPLER_OUTPUT_DP or NV_RS_KEPLER_OUTPUT_DVI. */
int nv_rs_kepler_display_detect(u32 gpu_id, u32 kind, struct nv_rs_kepler_monitor *out);
int nv_rs_kepler_display_enable(u32 gpu_id, u32 kind, struct nv_rs_kepler_modeset_result *out);
int nv_rs_kepler_display_blit(u32 gpu_id, const u8 *source, size_t len, u32 pitch,
                              u32 x, u32 y, u32 width, u32 height);
/* Experiment: flips the lit screen between two buffers aimed at scanline `target_line`; writes
 * forty result words to `out`. See plan/12-kepler_vblank_flip.md. */
int nv_rs_kepler_display_flip_probe(u32 gpu_id, u32 target_line, u32 kicks,
                                   u32 gap_frames, u32 crc, u32 deadline, u32 *out);
/* Beam position of the lit head without any lock (atomic context is fine): six words, scanline,
 * pixel, total lines, blank start, blank end, total pixels. -ENODEV while dark. */
int nv_rs_kepler_display_scanout(u32 gpu_id, u32 *out);
/* Double buffering: how many framebuffers the lit screen has (2: pictures are drawn into a hidden one
 * and flipped in at vblank), begin a picture (damage in; the rectangle to copy into the hidden buffer
 * out, four words), and finish it (the flip). -ENODEV while dark. */
int nv_rs_kepler_display_buffers(u32 gpu_id);
int nv_rs_kepler_display_frame_begin(u32 gpu_id, u32 x, u32 y, u32 width, u32 height, u32 *out);
int nv_rs_kepler_display_frame_end(u32 gpu_id);
/* Head CRC capture, for tests: start (1) writes one CRC per frame; stop (0) fills eighteen words
 * (entries, distinct, four most common value/count pairs, first eight in order). */
int nv_rs_kepler_display_crc(u32 gpu_id, u32 start, u32 *out);
int nv_rs_kepler_display_disable(u32 gpu_id, struct nv_rs_kepler_modeset_result *out);

#if defined(__KERNEL__) && defined(KBUILD_MODNAME)
/* Offers the display of one GPU to a display driver, and withdraws it. Removal
 * unbinds that driver, which turns the output off. */
void nv_rs_kepler_aux_add(struct device *parent, u32 gpu_id);
void nv_rs_kepler_aux_remove(u32 gpu_id);
#endif

#endif
