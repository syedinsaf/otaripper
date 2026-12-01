#[cfg(target_arch = "x86_64")]
use std::arch::x86_64::*;
use std::io;

/// Copies at least this large use non-temporal (streaming) stores when `allow_nt` is true.
pub(crate) const NT_THRESHOLD: usize = 1_048_576;

/// Writes sequential data across multiple extents with SIMD acceleration.
pub struct ExtentsWriter<'a, 'b> {
    extents: &'a mut [&'b mut [u8]],
    idx: usize,
    off: usize,
    simd: CpuSimd,
    allow_nt: bool,
}

impl<'a, 'b> ExtentsWriter<'a, 'b> {
    /// Create a new ExtentsWriter for writing to the given extents.
    pub(crate) fn new(extents: &'a mut [&'b mut [u8]], simd: CpuSimd, allow_nt: bool) -> Self {
        Self {
            extents,
            idx: 0,
            off: 0,
            simd,
            allow_nt,
        }
    }

    #[inline]
    fn current_extent_capacity(&self) -> usize {
        if self.idx < self.extents.len() {
            self.extents[self.idx].len().saturating_sub(self.off)
        } else {
            0
        }
    }

    /// Write data using optimized copying strategies with SIMD acceleration
    #[inline(always)]
    fn write_to_current_extent(&mut self, data: &[u8]) -> usize {
        let available = self.current_extent_capacity();
        if available == 0 || data.is_empty() {
            return 0;
        }
        let to_copy = available.min(data.len());

        // Bounds are guaranteed: current_extent_capacity() returned non-zero,
        // which ensures self.idx is valid and to_copy fits within the extent
        let extent = &mut self.extents[self.idx];
        let dest_slice = &mut extent[self.off..self.off + to_copy];
        let src_slice = &data[..to_copy];

        if self.allow_nt && to_copy >= NT_THRESHOLD {
            simd_copy_large(self.simd, src_slice, dest_slice, true);
        } else {
            dest_slice.copy_from_slice(src_slice);
        }

        self.off += to_copy;
        if self.off >= extent.len() {
            self.idx += 1;
            self.off = 0;
        }
        to_copy
    }
}

impl<'a, 'b> io::Write for ExtentsWriter<'a, 'b> {
    fn write(&mut self, mut buf: &[u8]) -> io::Result<usize> {
        let mut total_written = 0;

        while !buf.is_empty() {
            let written = self.write_to_current_extent(buf);
            if written == 0 {
                break; // no more capacity
            }

            total_written += written;
            buf = &buf[written..];
        }

        Ok(total_written)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

// Runtime CPU feature detection for SIMD acceleration.
// Cached via LazyLock; enable debug output with OTARIPPER_DEBUG_CPU=1.
#[cfg(target_arch = "x86_64")]
#[derive(Debug, Clone, Copy)]
pub(crate) enum CpuSimd {
    None,
    Sse2,
    Sse41,
    Avx2,
    Avx512,
}

#[cfg(target_arch = "x86_64")]
impl CpuSimd {
    fn detect() -> Self {
        let avx512f = is_x86_feature_detected!("avx512f");
        let avx512bw = is_x86_feature_detected!("avx512bw");
        let avx2 = is_x86_feature_detected!("avx2");
        let sse41 = is_x86_feature_detected!("sse4.1");
        let sse2 = is_x86_feature_detected!("sse2");

        let selected = if avx512f && avx512bw {
            CpuSimd::Avx512
        } else if avx2 {
            CpuSimd::Avx2
        } else if sse41 {
            CpuSimd::Sse41
        } else if sse2 {
            CpuSimd::Sse2
        } else {
            CpuSimd::None
        };

        if std::env::var("OTARIPPER_DEBUG_CPU").is_ok() {
            eprintln!("CPU Feature Detection:");
            eprintln!("  AVX512F: {}", avx512f);
            eprintln!("  AVX512BW: {}", avx512bw);
            eprintln!("  AVX2: {}", avx2);
            eprintln!("  SSE4.1: {}", sse41);
            eprintln!("  SSE2: {}", sse2);
            eprintln!("  Selected: {:?}", selected);
        }

        selected
    }

    pub(crate) fn get() -> Self {
        use std::sync::LazyLock;
        static DETECTED: LazyLock<CpuSimd> = LazyLock::new(CpuSimd::detect);
        *DETECTED
    }
}

// For non-x86_64 targets, we use a simple fallback enum
#[cfg(not(target_arch = "x86_64"))]
#[derive(Debug, Clone, Copy)]
pub(crate) enum CpuSimd {
    None,
}

#[cfg(not(target_arch = "x86_64"))]
impl CpuSimd {
    pub(crate) fn get() -> Self {
        if std::env::var("OTARIPPER_DEBUG_CPU").is_ok() {
            eprintln!(
                "CPU Feature Detection: ARM64/Other architecture - using scalar/NEON operations"
            );
        }
        CpuSimd::None
    }
}

/// Copies `src` into `dst`, using non-temporal streaming SIMD stores when `allow_nt` is true
/// and `src.len() >= NT_THRESHOLD`, and delegating smaller/cached copies to `copy_from_slice`.
#[inline]
pub(crate) fn simd_copy_large(simd: CpuSimd, src: &[u8], dst: &mut [u8], allow_nt: bool) {
    debug_assert_eq!(src.len(), dst.len());
    if allow_nt && src.len() >= NT_THRESHOLD {
        simd_copy_stream(simd, src, dst);
    } else {
        dst.copy_from_slice(src);
    }
}

#[cfg(target_arch = "x86_64")]
#[inline(always)]
fn simd_copy_stream(simd: CpuSimd, src: &[u8], dst: &mut [u8]) {
    match simd {
        // SAFETY: CpuSimd::Avx512 is only constructed when avx512f+avx512bw are detected at runtime.
        CpuSimd::Avx512 => unsafe { simd_copy_avx512_stream(src, dst) },
        // SAFETY: CpuSimd::Avx2 is only constructed when avx2 is detected at runtime.
        CpuSimd::Avx2 => unsafe { simd_copy_avx2_stream(src, dst) },
        CpuSimd::Sse41 | CpuSimd::Sse2 | CpuSimd::None => dst.copy_from_slice(src),
    }
}

#[cfg(not(target_arch = "x86_64"))]
#[inline(always)]
fn simd_copy_stream(_simd: CpuSimd, src: &[u8], dst: &mut [u8]) {
    dst.copy_from_slice(src);
}

#[inline(always)]
pub(crate) fn is_all_zero_with_simd(simd: CpuSimd, data: &[u8]) -> bool {
    cfg_select! {
        target_arch = "x86_64" => {
            match simd {
                // SAFETY: CpuSimd::Avx512 is gated on runtime avx512f+avx512bw detection.
                CpuSimd::Avx512 => unsafe { is_all_zero_avx512(data) },
                // SAFETY: CpuSimd::Avx2 is gated on runtime avx2 detection.
                CpuSimd::Avx2 => unsafe { is_all_zero_avx2(data) },
                // SAFETY: CpuSimd::Sse41 is gated on runtime sse4.1 detection.
                CpuSimd::Sse41 => unsafe { is_all_zero_sse41(data) },
                // SAFETY: CpuSimd::Sse2 is gated on runtime sse2 detection.
                CpuSimd::Sse2 => unsafe { is_all_zero_sse2(data) },
                CpuSimd::None => is_all_zero_scalar(data),
            }
        }
        _ => {
            let _ = simd;
            is_all_zero_scalar(data)
        }
    }
}

#[inline]
fn is_all_zero_scalar(data: &[u8]) -> bool {
    // 64-byte chunk OR reduction allows LLVM to auto-vectorize cleanly (including ARM64 NEON)
    // without per-byte early-exit branches.
    let (chunks, remainder) = data.as_chunks::<64>();
    for chunk in chunks {
        let mut acc = 0u64;
        let (words, _) = chunk.as_chunks::<8>();
        for w in words {
            acc |= u64::from_ne_bytes(*w);
        }
        if acc != 0 {
            return false;
        }
    }
    remainder.iter().all(|&b| b == 0)
}

// === Streaming Non-Temporal SIMD Copy Implementations ===

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx512f")]
unsafe fn simd_copy_avx512_stream(src: &[u8], dst: &mut [u8]) {
    if src.len() < NT_THRESHOLD {
        dst.copy_from_slice(src);
        return;
    }

    let src_ptr = src.as_ptr();
    let dst_ptr = dst.as_mut_ptr();

    // vmovntdq faults on a destination that is not 64-byte aligned, so copy
    // the unaligned head with a regular copy first.
    let misalign = (dst_ptr as usize) & 63;
    let head = if misalign == 0 { 0 } else { 64 - misalign };
    if head > 0 {
        dst[..head].copy_from_slice(&src[..head]);
    }

    let mut i = head;
    // 4x unrolled 64-byte blocks (256 bytes per iteration) to saturate write-combining buffers.
    let unroll_end = head + ((src.len() - head) & !255);
    while i < unroll_end {
        // SAFETY: i is in head..unroll_end so 256 bytes are in bounds, and dst_ptr.add(i) is 64-byte aligned.
        unsafe {
            let d0 = _mm512_loadu_si512(src_ptr.add(i) as *const __m512i);
            let d1 = _mm512_loadu_si512(src_ptr.add(i + 64) as *const __m512i);
            let d2 = _mm512_loadu_si512(src_ptr.add(i + 128) as *const __m512i);
            let d3 = _mm512_loadu_si512(src_ptr.add(i + 192) as *const __m512i);
            _mm512_stream_si512(dst_ptr.add(i) as *mut __m512i, d0);
            _mm512_stream_si512(dst_ptr.add(i + 64) as *mut __m512i, d1);
            _mm512_stream_si512(dst_ptr.add(i + 128) as *mut __m512i, d2);
            _mm512_stream_si512(dst_ptr.add(i + 192) as *mut __m512i, d3);
        }
        i += 256;
    }

    let simd_end = head + ((src.len() - head) & !63);
    while i < simd_end {
        // SAFETY: i is in head..simd_end so 64 bytes are in bounds, and dst_ptr.add(i) is 64-byte aligned.
        unsafe {
            let data = _mm512_loadu_si512(src_ptr.add(i) as *const __m512i);
            _mm512_stream_si512(dst_ptr.add(i) as *mut __m512i, data);
        }
        i += 64;
    }

    _mm_sfence(); // CRITICAL: Flushes non-temporal store buffers to RAM before signaling completion.

    if i < src.len() {
        dst[i..].copy_from_slice(&src[i..]);
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
#[inline]
unsafe fn simd_copy_avx2_stream(src: &[u8], dst: &mut [u8]) {
    if src.len() < NT_THRESHOLD {
        dst.copy_from_slice(src);
        return;
    }

    let src_ptr = src.as_ptr();
    let dst_ptr = dst.as_mut_ptr();

    // vmovntdq faults on a destination that is not 32-byte aligned, so copy
    // the unaligned head with a regular copy first.
    let misalign = (dst_ptr as usize) & 31;
    let head = if misalign == 0 { 0 } else { 32 - misalign };
    if head > 0 {
        dst[..head].copy_from_slice(&src[..head]);
    }

    let mut i = head;
    // 4x unrolled 32-byte blocks (128 bytes per iteration) to saturate write-combining buffers.
    let unroll_end = head + ((src.len() - head) & !127);
    while i < unroll_end {
        // SAFETY: i is in head..unroll_end so 128 bytes are in bounds, and dst_ptr.add(i) is 32-byte aligned.
        unsafe {
            let d0 = _mm256_loadu_si256(src_ptr.add(i) as *const __m256i);
            let d1 = _mm256_loadu_si256(src_ptr.add(i + 32) as *const __m256i);
            let d2 = _mm256_loadu_si256(src_ptr.add(i + 64) as *const __m256i);
            let d3 = _mm256_loadu_si256(src_ptr.add(i + 96) as *const __m256i);
            _mm256_stream_si256(dst_ptr.add(i) as *mut __m256i, d0);
            _mm256_stream_si256(dst_ptr.add(i + 32) as *mut __m256i, d1);
            _mm256_stream_si256(dst_ptr.add(i + 64) as *mut __m256i, d2);
            _mm256_stream_si256(dst_ptr.add(i + 96) as *mut __m256i, d3);
        }
        i += 128;
    }

    let simd_end = head + ((src.len() - head) & !31);
    while i < simd_end {
        // SAFETY: i is in head..simd_end so 32 bytes are in bounds, and dst_ptr.add(i) is 32-byte aligned.
        unsafe {
            let data = _mm256_loadu_si256(src_ptr.add(i) as *const __m256i);
            _mm256_stream_si256(dst_ptr.add(i) as *mut __m256i, data);
        }
        i += 32;
    }

    _mm_sfence(); // CRITICAL: Flushes non-temporal store buffers to RAM before signaling completion.

    if i < src.len() {
        dst[i..].copy_from_slice(&src[i..]);
    }
}

// === All-Zero Check Implementations (4x OR-unrolled) ===

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx512f", enable = "avx512bw")]
#[inline]
unsafe fn is_all_zero_avx512(data: &[u8]) -> bool {
    let ptr = data.as_ptr();
    let len = data.len();
    let mut i = 0;

    let unroll_end = len.saturating_sub(255);
    while i < unroll_end {
        // SAFETY: i < len.saturating_sub(255) guarantees 256 readable bytes at i.
        unsafe {
            let c0 = _mm512_loadu_si512(ptr.add(i) as *const __m512i);
            let c1 = _mm512_loadu_si512(ptr.add(i + 64) as *const __m512i);
            let c2 = _mm512_loadu_si512(ptr.add(i + 128) as *const __m512i);
            let c3 = _mm512_loadu_si512(ptr.add(i + 192) as *const __m512i);
            let combined = _mm512_or_si512(_mm512_or_si512(c0, c1), _mm512_or_si512(c2, c3));
            if _mm512_test_epi8_mask(combined, combined) != 0 {
                return false;
            }
        }
        i += 256;
    }

    let simd_end = len.saturating_sub(63);
    while i < simd_end {
        // SAFETY: i < len.saturating_sub(63) guarantees 64 readable bytes at i.
        unsafe {
            let chunk = _mm512_loadu_si512(ptr.add(i) as *const __m512i);
            if _mm512_test_epi8_mask(chunk, chunk) != 0 {
                return false;
            }
        }
        i += 64;
    }
    data[i..].iter().all(|&b| b == 0)
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
#[inline]
unsafe fn is_all_zero_avx2(data: &[u8]) -> bool {
    let ptr = data.as_ptr();
    let len = data.len();
    let mut i = 0;

    let unroll_end = len.saturating_sub(127);
    while i < unroll_end {
        // SAFETY: i < len.saturating_sub(127) guarantees 128 readable bytes at i.
        unsafe {
            let c0 = _mm256_loadu_si256(ptr.add(i) as *const __m256i);
            let c1 = _mm256_loadu_si256(ptr.add(i + 32) as *const __m256i);
            let c2 = _mm256_loadu_si256(ptr.add(i + 64) as *const __m256i);
            let c3 = _mm256_loadu_si256(ptr.add(i + 96) as *const __m256i);
            let combined = _mm256_or_si256(_mm256_or_si256(c0, c1), _mm256_or_si256(c2, c3));
            if _mm256_testz_si256(combined, combined) == 0 {
                return false;
            }
        }
        i += 128;
    }

    let simd_end = len.saturating_sub(31);
    while i < simd_end {
        // SAFETY: i < len.saturating_sub(31) guarantees 32 readable bytes at i.
        unsafe {
            let chunk = _mm256_loadu_si256(ptr.add(i) as *const __m256i);
            if _mm256_testz_si256(chunk, chunk) == 0 {
                return false;
            }
        }
        i += 32;
    }
    data[i..].iter().all(|&b| b == 0)
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse4.1")]
#[inline]
unsafe fn is_all_zero_sse41(data: &[u8]) -> bool {
    let ptr = data.as_ptr();
    let len = data.len();
    let mut i = 0;

    let unroll_end = len.saturating_sub(63);
    while i < unroll_end {
        // SAFETY: i < len.saturating_sub(63) guarantees 64 readable bytes at i.
        unsafe {
            let c0 = _mm_loadu_si128(ptr.add(i) as *const __m128i);
            let c1 = _mm_loadu_si128(ptr.add(i + 16) as *const __m128i);
            let c2 = _mm_loadu_si128(ptr.add(i + 32) as *const __m128i);
            let c3 = _mm_loadu_si128(ptr.add(i + 48) as *const __m128i);
            let combined = _mm_or_si128(_mm_or_si128(c0, c1), _mm_or_si128(c2, c3));
            if _mm_testz_si128(combined, combined) == 0 {
                return false;
            }
        }
        i += 64;
    }

    let simd_end = len.saturating_sub(15);
    while i < simd_end {
        // SAFETY: i < len.saturating_sub(15) guarantees 16 readable bytes at i.
        unsafe {
            let chunk = _mm_loadu_si128(ptr.add(i) as *const __m128i);
            if _mm_testz_si128(chunk, chunk) == 0 {
                return false;
            }
        }
        i += 16;
    }
    data[i..].iter().all(|&b| b == 0)
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse2")]
#[inline]
unsafe fn is_all_zero_sse2(data: &[u8]) -> bool {
    let ptr = data.as_ptr();
    let len = data.len();
    let mut i = 0;

    let unroll_end = len.saturating_sub(63);
    while i < unroll_end {
        // SAFETY: i < len.saturating_sub(63) guarantees 64 readable bytes at i.
        unsafe {
            let c0 = _mm_loadu_si128(ptr.add(i) as *const __m128i);
            let c1 = _mm_loadu_si128(ptr.add(i + 16) as *const __m128i);
            let c2 = _mm_loadu_si128(ptr.add(i + 32) as *const __m128i);
            let c3 = _mm_loadu_si128(ptr.add(i + 48) as *const __m128i);
            let combined = _mm_or_si128(_mm_or_si128(c0, c1), _mm_or_si128(c2, c3));
            let zero = _mm_setzero_si128();
            let cmp = _mm_cmpeq_epi8(combined, zero);
            if _mm_movemask_epi8(cmp) != 0xFFFF {
                return false;
            }
        }
        i += 64;
    }

    let simd_end = len.saturating_sub(15);
    while i < simd_end {
        // SAFETY: i < len.saturating_sub(15) guarantees 16 readable bytes at i.
        unsafe {
            let chunk = _mm_loadu_si128(ptr.add(i) as *const __m128i);
            let zero = _mm_setzero_si128();
            let cmp = _mm_cmpeq_epi8(chunk, zero);
            if _mm_movemask_epi8(cmp) != 0xFFFF {
                return false;
            }
        }
        i += 16;
    }
    data[i..].iter().all(|&b| b == 0)
}

#[cfg(all(test, target_arch = "x86_64"))]
mod tests {
    use super::*;

    /// Non-temporal stores (`vmovntdq`) fault on unaligned destinations.
    /// Decompressors return short reads, so `ExtentsWriter` can land a full
    /// 1 MiB write at any offset inside an extent. Sweep all 64 alignments
    /// for every SIMD level this CPU supports.
    #[test]
    fn large_copy_handles_any_dst_alignment() {
        let mut levels = vec![CpuSimd::None, CpuSimd::Sse2];
        if is_x86_feature_detected!("sse4.1") {
            levels.push(CpuSimd::Sse41);
        }
        if is_x86_feature_detected!("avx2") {
            levels.push(CpuSimd::Avx2);
        }
        if is_x86_feature_detected!("avx512f") && is_x86_feature_detected!("avx512bw") {
            levels.push(CpuSimd::Avx512);
        }

        let len = NT_THRESHOLD + 37;
        let src: Vec<u8> = (0..len).map(|i| (i % 251) as u8).collect();
        let mut backing = vec![0u8; len + 64];
        for simd in levels {
            for misalign in 0..64 {
                backing.fill(0);
                let dst = &mut backing[misalign..misalign + len];
                simd_copy_large(simd, &src, dst, true);
                assert!(
                    dst == &src[..],
                    "{simd:?}: copy mismatch at misalign {misalign}"
                );
            }
        }
    }

    #[test]
    fn is_all_zero_checks_all_simd_levels() {
        let mut levels = vec![CpuSimd::None, CpuSimd::Sse2];
        if is_x86_feature_detected!("sse4.1") {
            levels.push(CpuSimd::Sse41);
        }
        if is_x86_feature_detected!("avx2") {
            levels.push(CpuSimd::Avx2);
        }
        if is_x86_feature_detected!("avx512f") && is_x86_feature_detected!("avx512bw") {
            levels.push(CpuSimd::Avx512);
        }

        let mut buf = vec![0u8; 512 + 37];
        for simd in &levels {
            assert!(is_all_zero_with_simd(*simd, &buf));
        }

        for idx in [0usize, 17, 63, 64, 127, 255, buf.len() - 1] {
            buf.fill(0);
            buf[idx] = 1;
            for simd in &levels {
                assert!(
                    !is_all_zero_with_simd(*simd, &buf),
                    "missed non-zero byte at {idx} for {simd:?}"
                );
            }
        }
    }
}
