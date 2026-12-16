use std::arch::x86_64::*;

// Keep the ABI scalar so an LLVM caller can observe each vector result,
// including the top lanes, without imposing AVX2 on the caller.
#[inline(never)]
#[no_mangle]
pub unsafe fn packed_sse2(a: *const u8, b: *const u8, out: *mut u8) {
    let a = _mm_loadu_si128(a.cast());
    let b = _mm_loadu_si128(b.cast());
    _mm_storeu_si128(out.cast(), _mm_mullo_epi16(a, b));
    _mm_storeu_si128(out.add(16).cast(), _mm_mulhi_epu16(a, b));
    _mm_storeu_si128(out.add(32).cast(), _mm_subs_epu8(a, b));
    _mm_storeu_si128(out.add(48).cast(), _mm_subs_epi8(a, b));
    _mm_storeu_si128(out.add(64).cast(), _mm_subs_epu16(a, b));
    _mm_storeu_si128(out.add(80).cast(), _mm_subs_epi16(a, b));
}

#[inline(never)]
#[no_mangle]
#[target_feature(enable = "avx2")]
pub unsafe fn packed_avx2(a: *const u8, b: *const u8, out: *mut u8) {
    let a = _mm256_loadu_si256(a.cast());
    let b = _mm256_loadu_si256(b.cast());
    _mm256_storeu_si256(out.cast(), _mm256_mullo_epi16(a, b));
    _mm256_storeu_si256(out.add(32).cast(), _mm256_mulhi_epu16(a, b));
    _mm256_storeu_si256(out.add(64).cast(), _mm256_subs_epu8(a, b));
    _mm256_storeu_si256(out.add(96).cast(), _mm256_subs_epi8(a, b));
    _mm256_storeu_si256(out.add(128).cast(), _mm256_subs_epu16(a, b));
    _mm256_storeu_si256(out.add(160).cast(), _mm256_subs_epi16(a, b));
    _mm256_storeu_si256(out.add(192).cast(), _mm256_permutevar8x32_epi32(a, b));
}

// Use the full register after extracting the low lane. Narrow stores must
// not touch the gaps, and reading lane zero must not clear any other lane.
#[inline(never)]
#[no_mangle]
#[target_feature(enable = "avx2")]
pub unsafe fn views_256(src: *const u8, out: *mut u8) {
    let v = _mm256_loadu_si256(src.cast());
    _mm_storeu_si128(out.cast(), _mm256_castsi256_si128(v));
    _mm_storeu_si128(out.add(17).cast(), _mm256_extracti128_si256::<1>(v));
    _mm256_storeu_si256(out.add(68).cast(), v);
}

#[inline(never)]
#[no_mangle]
#[target_feature(enable = "avx512f")]
pub unsafe fn views_512(src: *const u8, out: *mut u8) {
    let v = _mm512_loadu_si512(src.cast());
    _mm_storeu_si128(out.cast(), _mm512_castsi512_si128(v));
    _mm_storeu_si128(out.add(17).cast(), _mm512_extracti32x4_epi32::<1>(v));
    _mm_storeu_si128(out.add(34).cast(), _mm512_extracti32x4_epi32::<2>(v));
    _mm_storeu_si128(out.add(51).cast(), _mm512_extracti32x4_epi32::<3>(v));
    _mm512_storeu_si512(out.add(68).cast(), v);
}
