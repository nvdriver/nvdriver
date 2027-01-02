/* SPDX-License-Identifier: GPL-2.0 */
/*
 * Integer forms of stock 580's display LUT and CSC value conversions.  No kernel dependencies
 * beyond u16/u32/u64/s32, so tests/kms-lut compiles this header on the host and checks it
 * against IEEE arithmetic.
 */
#ifndef NV_RS_KMS_LUT_H
#define NV_RS_KMS_LUT_H

/* nvUnorm10ToFp16(i) = i / 1024 as FP16; exact for i < 1024, so integer bit assembly suffices. */
static inline u16 nv_rs_lut_unorm10_to_fp16(u32 i)
{
	u32 e;

	if (i == 0)
		return 0;
	e = 31U - (u32)__builtin_clz(i);
	return (u16)(((e + 5U) << 10) | ((i << (10U - e)) & 0x3ffU));
}

/*
 * nvUnormToFp16(c, 65535.0f) as stock nvEvoFillLUTSurfaceC5 calls it:
 * f32_to_f16(f32_div(ui32_to_f32(c), 65535.0f)), both steps softfloat round-to-nearest-even.
 * The f32 quotient is rebuilt exactly as q * 2^(e - 23) with q in [2^23, 2^24), then rounded
 * to FP16 from that f32 value, so double rounding matches stock.
 */
static inline u16 nv_rs_lut_unorm16_to_fp16(u16 c)
{
	u64 n, q, r, rem, half, m;
	u32 s;
	int e;

	if (c == 0)
		return 0;
	if (c == 0xffffU)
		return 0x3c00U;
	/* 2^e <= c / 65535 < 2^(e + 1), e in [-16, -1] */
	e = -1;
	while (((u64)c << -e) < 0xffffULL)
		e--;
	n = (u64)c << (23 - e);
	q = n / 0xffffULL;
	r = n % 0xffffULL;
	if (2U * r > 0xffffULL || (2U * r == 0xffffULL && (q & 1U)))
		q++;
	if (q == (1ULL << 24)) {
		q >>= 1;
		e++;
	}
	if (e >= -14) {
		m = q >> 13;
		rem = q & 0x1fffU;
		if (rem > 0x1000U || (rem == 0x1000U && (m & 1U)))
			m++;
		/* m == 2^11 carries into the exponent */
		return (u16)(((u32)(e + 15) << 10) + (u32)m - 0x400U);
	}
	/* subnormal: units of 2^-24; m == 0x400 is the smallest normal, same encoding */
	s = (u32)(-(e + 1));
	m = q >> s;
	rem = q & ((1ULL << s) - 1U);
	half = 1ULL << (s - 1U);
	if (rem > half || (rem == half && (m & 1U)))
		m++;
	return (u16)m;
}

/*
 * Stock ColorToLUTEntry / GammaToEvo (nvdisplay 2, C37x LUTs): a 16-bit ramp value in EVO's
 * 14-bit shifted range with the low 3 bits cleared for HW bug 813188.
 */
static inline u16 nv_rs_lut_unorm16_to_evo14(u16 v)
{
	return (u16)(((v >> 2) & ~7U) + 24576U);
}

/*
 * Stock nvidia-drm ctm_val_to_csc_val: DRM CTM S31.32 sign-magnitude to NVKMS S15.16 two's
 * complement, low 16 fraction bits dropped.  A value outside the window's `bits` wide signed
 * coefficient is clamped to it (stock divergence SD-1963b): stock drops the high bits (DRF_NUM in
 * SetCscMatrixC3 / SetCsc11MatrixC5), so 16.0 becomes 0 or changes sign.
 */
static inline s32 nv_rs_lut_ctm_to_csc(u64 v, u32 bits)
{
	u64 max = (1ULL << (bits - 1U)) - 1U, m = (v & ~(1ULL << 63)) >> 16;

	if (v >> 63)
		return m > max ? -(s32)max - 1 : -(s32)m;
	return m > max ? (s32)max : (s32)m;
}

/*
 * Entry `i` of `size` of a ramp with only `len` entries lies `rem` / (size - 1) of the way from
 * its value `a` to the next one, `b`; rounded to nearest.
 */
static inline u16 nv_rs_lut_lerp(u16 a, u16 b, u32 rem, u32 size)
{
	return (u16)(((u32)a * (size - 1U - rem) + (u32)b * rem + (size - 1U) / 2U) / (size - 1U));
}

#endif /* NV_RS_KMS_LUT_H */
