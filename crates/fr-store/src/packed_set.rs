//! Packed string-set encoding — the succinct, listpack-style representation for
//! SMALL generic (non-integer) sets that sit behind `OBJECT ENCODING listpack`.
//!
//! fr currently stores such sets in an `IndexSet<Vec<u8>>`: one heap block plus a
//! hash-table slot *per member*. Redis instead packs a small set into a single
//! contiguous listpack buffer (one allocation, cache-friendly linear scan), only
//! promoting to a hash table at the `set-max-listpack-entries` / `-value`
//! threshold. fr already does the integer case (`SetValue::Int` = sorted
//! `Vec<i64>`); this is the string analogue (frankenredis-9mh3o).
//!
//! STEP 1 (this file): the primitive + an `IndexSet`-equivalence proof. Wiring it
//! into `SetValue` (SADD/SREM/SISMEMBER/SMEMBERS/…) is a mechanical follow-up to
//! be done when fr-store is not being concurrently edited. Behaviour is identical
//! to an insertion-ordered `IndexSet`: dedup on insert, iteration in insertion
//! order, removal preserves the order of the survivors — so SMEMBERS/SSCAN/SPOP
//! output is byte-for-byte unchanged.

// ─────────────── single-indirection mimalloc-aligned PackedSlab ──────────────

/// Mode sentinel in [`PackedHeader::arg0`] / [`PackedHeader::arg1`] indicating
/// variable-length varint-framed records rather than fixed-width stride packing.
pub(crate) const PACKED_VARINT_MODE: u8 = u8::MAX;

/// Round a requested heap allocation size up to mimalloc's actual committed block
/// size class (x86_64 64-bit word = 8 B). Returns 0 for zero-sized allocations.
#[must_use]
#[inline]
pub(crate) fn mimalloc_size_class(bytes: usize) -> usize {
    if bytes == 0 {
        return 0;
    }
    if bytes <= 8 {
        return 8;
    }
    if bytes <= 64 {
        return bytes.div_ceil(8) * 8;
    }
    if bytes <= 128 {
        return bytes.div_ceil(16) * 16;
    }
    if bytes <= 256 {
        return bytes.div_ceil(32) * 32;
    }
    if bytes <= 512 {
        return bytes.div_ceil(64) * 64;
    }
    if bytes <= 1024 {
        return bytes.div_ceil(128) * 128;
    }
    if bytes <= 2048 {
        return bytes.div_ceil(256) * 256;
    }
    if bytes <= 4096 {
        return bytes.div_ceil(512) * 512;
    }
    if bytes <= 8192 {
        return bytes.div_ceil(1024) * 1024;
    }
    if bytes <= 16_384 {
        return bytes.div_ceil(2048) * 2048;
    }
    if bytes <= 32_768 {
        return bytes.div_ceil(4096) * 4096;
    }
    if bytes <= 65_536 {
        return bytes.div_ceil(8192) * 8192;
    }
    if bytes <= 131_072 {
        return bytes.div_ceil(16_384) * 16_384;
    }
    bytes.div_ceil(4096) * 4096
}

/// Compact 8-byte header stored inline at the start of every single-allocation
/// [`PackedSlab<N>`]. Alignment is 2 so `size_of::<PackedSlab<N>>() == 8 + N`
/// for every even `N` with zero interior or trailing padding.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PackedHeader {
    /// Active payload bytes used inside `data[..byte_len as usize]`.
    pub(crate) byte_len: u16,
    /// Element count (entries for List/Set/ZSet; field-value pairs for Hash).
    pub(crate) count: u16,
    /// Fixed-length mode tag 0:
    /// - [`PACKED_VARINT_MODE`] (`255`): varint-framed records
    /// - `0..=64`: every element (or Hash field) has exact length `arg0`
    pub(crate) arg0: u8,
    /// Mode tag 1:
    /// - Hash: `fixed_vlen` (`0..=64` or [`PACKED_VARINT_MODE`])
    /// - List: flags (`bit 0 = decided_by_write`)
    /// - ZSet: `max_member_len` (`0..=64`)
    /// - Set: unused (`0`)
    pub(crate) arg1: u8,
    /// Auxiliary metadata:
    /// - Hash: `total_payload_bytes` (exact sum of all field + value byte lengths)
    /// - List: `lp_bytes` (exact single-listpack `lpBytes`, `<= u16::MAX`)
    /// - Set / ZSet: unused (`0`)
    pub(crate) aux: u16,
}

const _: () = assert!(std::mem::size_of::<PackedHeader>() == 8);

/// Zero-sized empty collection marker. `Box::new(EmptySlab)` performs zero heap
/// allocations while satisfying the 16-byte `Box<dyn Storage>` handle.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct EmptySlab;

/// Single-allocation packed collection slab sized directly to mimalloc size
/// classes (`8 + N` bytes total).
#[derive(Clone, Copy, Debug)]
pub(crate) struct PackedSlab<const N: usize> {
    pub(crate) header: PackedHeader,
    pub(crate) data: [u8; N],
}

/// Arbitrary-size fallback for packed representations that exceed the largest
/// fixed slab class (16,376 payload bytes), e.g. updating an existing field in
/// a packed hash with a large value.
#[derive(Clone, Debug)]
pub(crate) struct FallbackPacked {
    pub(crate) header: PackedHeader,
    pub(crate) total_payload_bytes: usize,
    pub(crate) data: Vec<u8>,
}

/// Largest payload capacity served by a single-allocation [`PackedSlab`].
/// Larger rare packed collections (e.g. raised `*-max-listpack-value`) fall
/// back cleanly to [`FallbackPacked`], keeping binary `.text` compact.
pub(crate) const MAX_PACKED_SLAB_DATA: usize = 2_040;

/// Allocate the tightest mimalloc-v3-aligned [`PackedSlab<N>`] holding at least
/// `needed` bytes and populate `slab.data[..needed]` via `fill`.
///
/// Sizing subtlety (verified against `libmimalloc-sys` v3 `alloc-aligned.c`):
/// Rust's `mimalloc` GlobalAlloc always calls `mi_malloc_aligned(size, align)`.
/// Because `PackedHeader` has `align == 2`, mimalloc v3's natural-alignment fast
/// path (`mi_malloc_is_naturally_aligned`) accepts power-of-two bins up to 4 KiB
/// (`16, 32, 64, 128, 256, 512, 1024, 2048` -> `N = bin - 8`), while non-power-of-two
/// bins (`24, 40, 48, 56, 80, 96, 112, 160, 192, 224, 320, 384, 448, 640, 768, 896,
/// 1280, 1536, 1792`) route through `oversize = size + align - 1 = size + 1`.
/// Using `N = bin - 10` (`size_of == bin - 2`, so `oversize == bin - 1 <= bin`)
/// prevents a 1-byte spillover into the next mimalloc bin on EVERY non-power-of-two
/// collection!
///
/// The inner dispatch takes `&mut dyn FnMut(&mut [u8])` with `#[inline(never)]`
/// so closure types are NEVER monomorphized across the 22 slab sizes (saving
/// ~220+ KB of `.text` / `RssFile`).
macro_rules! define_packed_slab_allocator {
    ($fn_name:ident, $trait_name:ident) => {
        #[inline]
        fn $fn_name<F>(
            needed: usize,
            header: crate::packed_set::PackedHeader,
            total_payload_bytes: usize,
            fill: F,
        ) -> Box<dyn $trait_name>
        where
            F: FnOnce(&mut [u8]),
        {
            #[inline(never)]
            fn dispatch(
                needed: usize,
                header: crate::packed_set::PackedHeader,
                total_payload_bytes: usize,
                fill: &mut dyn FnMut(&mut [u8]),
            ) -> Box<dyn $trait_name> {
                #[inline(never)]
                fn alloc_slab<const N: usize>(
                    needed: usize,
                    header: crate::packed_set::PackedHeader,
                    fill: &mut dyn FnMut(&mut [u8]),
                ) -> Box<dyn $trait_name> {
                    let mut slab = Box::new(crate::packed_set::PackedSlab::<N> {
                        header,
                        data: [0u8; N],
                    });
                    fill(&mut slab.data[..needed]);
                    slab
                }

                match needed {
                    0..=8 => alloc_slab::<8>(needed, header, fill),
                    9..=14 => alloc_slab::<14>(needed, header, fill),
                    15..=24 => alloc_slab::<24>(needed, header, fill),
                    25..=30 => alloc_slab::<30>(needed, header, fill),
                    31..=38 => alloc_slab::<38>(needed, header, fill),
                    39..=46 => alloc_slab::<46>(needed, header, fill),
                    47..=56 => alloc_slab::<56>(needed, header, fill),
                    57..=70 => alloc_slab::<70>(needed, header, fill),
                    71..=86 => alloc_slab::<86>(needed, header, fill),
                    87..=102 => alloc_slab::<102>(needed, header, fill),
                    103..=120 => alloc_slab::<120>(needed, header, fill),
                    121..=150 => alloc_slab::<150>(needed, header, fill),
                    151..=182 => alloc_slab::<182>(needed, header, fill),
                    183..=214 => alloc_slab::<214>(needed, header, fill),
                    215..=248 => alloc_slab::<248>(needed, header, fill),
                    249..=310 => alloc_slab::<310>(needed, header, fill),
                    311..=374 => alloc_slab::<374>(needed, header, fill),
                    375..=438 => alloc_slab::<438>(needed, header, fill),
                    439..=504 => alloc_slab::<504>(needed, header, fill),
                    505..=630 => alloc_slab::<630>(needed, header, fill),
                    631..=758 => alloc_slab::<758>(needed, header, fill),
                    759..=886 => alloc_slab::<886>(needed, header, fill),
                    887..=1016 => alloc_slab::<1016>(needed, header, fill),
                    1017..=1270 => alloc_slab::<1270>(needed, header, fill),
                    1271..=1526 => alloc_slab::<1526>(needed, header, fill),
                    1527..=1782 => alloc_slab::<1782>(needed, header, fill),
                    1783..=2040 => alloc_slab::<2040>(needed, header, fill),
                    _ => {
                        let mut data = vec![0u8; needed];
                        fill(&mut data);
                        Box::new(crate::packed_set::FallbackPacked {
                            header,
                            total_payload_bytes,
                            data,
                        })
                    }
                }
            }

            let mut fill_opt = Some(fill);
            dispatch(needed, header, total_payload_bytes, &mut |dst| {
                if let Some(f) = fill_opt.take() {
                    f(dst);
                }
            })
        }
    };
}
pub(crate) use define_packed_slab_allocator;

/// A set of byte-string members packed into one buffer as a sequence of
/// `[varint length][raw bytes]` records, in insertion order.
///
/// Membership and removal are an O(n) linear scan, which is the correct trade
/// below the listpack→hashtable threshold (n ≤ 128, members ≤ 64 bytes): the
/// whole set is one allocation walked linearly in cache, versus n pointer
/// chases into separately-allocated `Vec`s plus hash-table overhead.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PackedStrSet {
    buf: Vec<u8>,
    len: u32,
}

#[allow(dead_code)]
impl PackedStrSet {
    #[must_use]
    pub fn new() -> Self {
        Self {
            buf: Vec::new(),
            len: 0,
        }
    }

    #[must_use]
    pub fn with_capacity(bytes: usize) -> Self {
        Self {
            buf: Vec::with_capacity(bytes),
            len: 0,
        }
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.len as usize
    }

    /// Size of the packed payload in bytes (varint headers + member bytes).
    #[must_use]
    pub(crate) fn inner_heap_bytes(&self) -> usize {
        mimalloc_size_class(self.buf.capacity())
    }

    #[must_use]
    pub fn byte_len(&self) -> usize {
        self.buf.len()
    }

    /// Iterate members in insertion order (matches `IndexSet` iteration).
    #[must_use]
    pub fn iter(&self) -> PackedStrSetIter<'_> {
        PackedStrSetIter {
            buf: &self.buf,
            pos: 0,
            remaining: self.len as usize,
            fixed_elem_len: PACKED_VARINT_MODE,
        }
    }

    #[must_use]
    pub fn contains(&self, member: &[u8]) -> bool {
        self.iter().any(|m| m == member)
    }

    /// Insert `member`; returns `true` if it was newly added, `false` if it was
    /// already present (matching `IndexSet::insert`).
    pub fn insert(&mut self, member: &[u8]) -> bool {
        if self.contains(member) {
            return false;
        }
        write_varint(&mut self.buf, member.len());
        self.buf.extend_from_slice(member);
        self.len += 1;
        true
    }

    /// Append `member` WITHOUT the duplicate-scan `insert` performs — the caller
    /// guarantees `member` is not already present (bulk RDB/build path). O(member.len())
    /// per call versus `insert`'s O(n) `contains` scan, so building from N unique
    /// members is O(total bytes) instead of O(n²).
    // (BlackThrush 2026-08-26) `#[inline(always)]`, not `#[inline]`: once per
    // ELEMENT on the RDB path; the plain hint is declined at this body size
    // (9d7be9b44).
    #[inline(always)]
    pub fn append(&mut self, member: &[u8]) {
        write_varint(&mut self.buf, member.len());
        self.buf.extend_from_slice(member);
        self.len += 1;
    }

    /// Remove `member`; returns `true` if it was present. Survivors keep their
    /// relative (insertion) order.
    pub fn remove(&mut self, member: &[u8]) -> bool {
        let mut pos = 0;
        while pos < self.buf.len() {
            let (mlen, data_start) = read_varint(&self.buf, pos);
            let data_end = data_start + mlen;
            if self.buf[data_start..data_end] == *member {
                self.buf.drain(pos..data_end);
                self.len -= 1;
                return true;
            }
            pos = data_end;
        }
        false
    }

    /// Remove the member at 0-based `idx`, invoking `f` with its borrowed slice
    /// before draining its record from `self.buf`. Single-pass O(idx) scan with
    /// zero byte-slice equality comparisons and zero heap allocation when `f`
    /// streams the slice directly into the wire buffer. (frankenredis-ohsk5)
    pub fn pop_index_with<R>(&mut self, idx: usize, f: impl FnOnce(Option<&[u8]>) -> R) -> R {
        if idx >= self.len as usize {
            return f(None);
        }
        let mut pos = 0;
        for _ in 0..idx {
            let (mlen, data_start) = read_varint(&self.buf, pos);
            pos = data_start + mlen;
        }
        let (mlen, data_start) = read_varint(&self.buf, pos);
        let data_end = data_start + mlen;
        let out = f(Some(&self.buf[data_start..data_end]));
        self.buf.drain(pos..data_end);
        self.len -= 1;
        out
    }

    pub fn pop_index(&mut self, idx: usize) -> Option<Vec<u8>> {
        self.pop_index_with(idx, |m| m.map(<[u8]>::to_vec))
    }
}

impl<'a> FromIterator<&'a [u8]> for PackedStrSet {
    fn from_iter<I: IntoIterator<Item = &'a [u8]>>(iter: I) -> Self {
        let mut s = Self::new();
        for m in iter {
            s.insert(m);
        }
        s
    }
}

/// Borrowing iterator over packed members, in insertion order.
pub struct PackedStrSetIter<'a> {
    pub(crate) buf: &'a [u8],
    pub(crate) pos: usize,
    pub(crate) remaining: usize,
    pub(crate) fixed_elem_len: u8,
}

impl<'a> Iterator for PackedStrSetIter<'a> {
    type Item = &'a [u8];

    fn next(&mut self) -> Option<&'a [u8]> {
        if self.remaining == 0 {
            return None;
        }
        if self.fixed_elem_len != PACKED_VARINT_MODE {
            let flen = usize::from(self.fixed_elem_len);
            let start = self.pos;
            let end = start + flen;
            self.pos = end;
            self.remaining -= 1;
            return Some(&self.buf[start..end]);
        }
        if self.pos >= self.buf.len() {
            return None;
        }
        let (mlen, data_start) = read_varint(self.buf, self.pos);
        let data_end = data_start + mlen;
        self.pos = data_end;
        self.remaining = self.remaining.saturating_sub(1);
        Some(&self.buf[data_start..data_end])
    }

    #[inline]
    fn size_hint(&self) -> (usize, Option<usize>) {
        (self.remaining, Some(self.remaining))
    }
}

impl<'a> ExactSizeIterator for PackedStrSetIter<'a> {}

/// LEB128 unsigned varint: 1 byte for lengths < 128 (the common case for
/// listpack-eligible members ≤ 64 bytes), growing 7 bits at a time.
#[inline]
pub(crate) const fn varint_len(mut n: usize) -> usize {
    let mut len = 1;
    while n >= 0x80 {
        n >>= 7;
        len += 1;
    }
    len
}

#[inline]
pub(crate) fn write_varint(buf: &mut Vec<u8>, n: usize) {
    write_varint_impl::<true, false>(buf, n);
}

/// `write_varint` for a value that is NOT bounded by `PACKED_MAX_ENTRIES`.
///
/// (BlackThrush 2026-08-26) Only `PackedStreamLog::from_sorted_entries_impl`'s
/// FIELD DICTIONARY INDEX needs this: it is bounded by the number of DISTINCT field
/// names in the stream (800 on a 400-entry varying-schema stream), not by the 128
/// that makes the single-byte arm above a near-certainty everywhere else.
///
/// It is a SEPARATE INSTANTIATION rather than a wider arm inside `write_varint`
/// because `write_varint_impl` is `#[inline]` and widening it in place changed the
/// inlined body at EVERY call site. Measured, that cost the same-fields stream arm
/// +0.337 pct (443,358.7 -> 444,852.6 instr/op, three draws, all A/A nulls PASS)
/// even though that arm never EXECUTES the wide branch -- its indices are 0 and 1.
/// Pure code layout. Splitting the call site keeps `write_varint::<true, false>`
/// byte-identical for every other caller instead of making them all pay for a
/// branch only one caller reaches.
#[inline]
fn write_varint_index(buf: &mut Vec<u8>, n: usize) {
    write_varint_impl::<true, true>(buf, n);
}

/// (frankenredis-33832) Write-side twin of [`read_varint_impl`]'s `FAST` arm.
///
/// `FAST = true` emits a single-byte varint (`n < 0x80`) directly instead of
/// entering the shift-accumulate loop. Every packed member is at most
/// `PACKED_MAX_VALUE` (64) bytes and every packed map holds at most
/// `PACKED_MAX_ENTRIES` (128) entries, so on the packed BUILD path — which is what
/// RESTORE uses — the length is a single byte in essentially every call. The loop
/// form still costs a mask, a shift, a compare and a branch before it can push that
/// one byte. `PackedStrMap::append` measured 92 instructions per pair on a
/// 100-field RESTORE with the cost spread thin across exactly this kind of
/// bookkeeping.
///
/// Multi-byte values fall through to the byte-identical prior loop, so the encoding
/// is unchanged for every input. `FAST = false` is the prior code, kept so the
/// byte-identity gate can compare the two arms in one binary — the same convention
/// `read_varint_impl` uses.
#[inline]
fn write_varint_impl<const FAST: bool, const WIDE: bool>(buf: &mut Vec<u8>, mut n: usize) {
    if FAST && n < 0x80 {
        buf.push(n as u8);
        return;
    }
    // (BlackThrush 2026-08-26) TWO-BYTE ARM. The single-byte arm's premise above --
    // "every packed map holds at most PACKED_MAX_ENTRIES (128) entries, so the
    // length is a single byte in essentially every call" -- is true of
    // `PackedStrMap` and FALSE of the caller added later:
    // `PackedStreamLog::from_sorted_entries_impl` writes a FIELD DICTIONARY INDEX,
    // which is bounded by the number of DISTINCT field names in the stream, not by
    // PACKED_MAX_ENTRIES. A 400-entry stream with a varying schema holds 800 names,
    // so the index needs two bytes for ~84 pct of fields and every one of those
    // fell through to the loop.
    //
    // Measured on that arm (400 entries, --varyfields, --dump-instr per-address):
    // the loop body at +0x820 is ~1.7 executions per field and the whole
    // arena-write region is 47 pct of `from_sorted_entries_impl`'s self cost, i.e.
    // 99.7 of its 212 instructions per field. The loop costs ~14 instructions PER
    // BYTE because `Vec::push` re-checks capacity and reloads the arena pointer and
    // length from the stack on every byte -- the pre-`reserve`d arena cannot help,
    // since `push` still cannot prove the check away.
    //
    // A CONSTANT-LENGTH `extend_from_slice` lowers to a single two-byte store under
    // one capacity check and one length update, with no `memcpy` call (the length
    // is a compile-time 2, so LLVM never emits one -- which is why this is not the
    // rejected "kill the small memcpy calls" lever).
    //
    // Byte-identical by construction: for `0x80 <= n < 0x4000` LEB128 is
    // `[(n & 0x7f) | 0x80, n >> 7]`, and `n >> 7 < 0x80` so the second byte's
    // continuation bit is clear. `(n as u8) | 0x80` equals `(n & 0x7f) | 0x80`
    // because the OR forces bit 7 regardless of what truncation left there.
    // `write_varint_fast_path_is_byte_identical_and_round_trips` compares this arm
    // against `FAST = false` in the same binary over 0..1000 plus 0x7f/0x80/0x3fff/
    // 0x4000 and round-trips each through `read_varint`, so a mistake here fails a
    // gate rather than silently changing the arena encoding.
    if FAST && WIDE && n < 0x4000 {
        buf.extend_from_slice(&[(n as u8) | 0x80, (n >> 7) as u8]);
        return;
    }
    loop {
        let mut byte = (n & 0x7f) as u8;
        n >>= 7;
        if n != 0 {
            byte |= 0x80;
        }
        buf.push(byte);
        if n == 0 {
            break;
        }
    }
}

pub(crate) fn encode_varint_array(mut n: usize) -> ([u8; 10], usize) {
    let mut buf = [0u8; 10];
    let mut len = 0usize;
    loop {
        let mut byte = (n & 0x7f) as u8;
        n >>= 7;
        if n != 0 {
            byte |= 0x80;
        }
        buf[len] = byte;
        len += 1;
        if n == 0 {
            break;
        }
    }
    (buf, len)
}

/// Read a LEB128 varint starting at `pos`; returns `(value, index_after_varint)`.
#[inline]
pub(crate) fn read_varint(buf: &[u8], pos: usize) -> (usize, usize) {
    read_varint_impl::<true>(buf, pos)
}

/// (frankenredis-pipsm) `FAST = true` returns single-byte varints (`< 0x80`) before entering
/// the generic shift-accumulate loop. Field/value lengths are almost always < 128, and the
/// arena read path (`cfm_decode` / `cfm_field_range` / probe walks) pays this decode two per
/// entry on every collection read — the live post-vlis9 HGETALL(10k) profile puts
/// `CompactFieldMap::get_index` at 14.46% self. Multi-byte varints fall through to the exact
/// prior loop (one redundant, perfectly-predicted re-load of the first byte). `FAST = false`
/// is the prior code, kept for the byte-identity gate test.
#[inline]
fn read_varint_impl<const FAST: bool>(buf: &[u8], mut pos: usize) -> (usize, usize) {
    if FAST {
        let byte = buf[pos];
        if byte < 0x80 {
            return (byte as usize, pos + 1);
        }
    }
    let mut result = 0usize;
    let mut shift = 0u32;
    loop {
        let byte = buf[pos];
        pos += 1;
        result |= ((byte & 0x7f) as usize) << shift;
        if byte & 0x80 == 0 {
            break;
        }
        shift += 7;
    }
    (result, pos)
}

// `SetMember` / `SetHashTable` (the former inline-or-heap IndexSet backing for
// the Hash variant) were superseded by `CompactStrSet` (frankenredis-ideww).

/// Storage-promotion thresholds: above these a packed set switches to the
/// hashtable so membership/removal stay sub-linear. They only bound how large
/// the O(n) packed scan grows — the observable OBJECT ENCODING `listpack`/
/// `hashtable` flag is tracked separately (and stickily) by the Store from the
/// *configured* thresholds, so the exact storage-promotion point is unobservable.
pub(crate) const PACKED_MAX_ENTRIES: usize = 128;
pub(crate) const PACKED_MAX_VALUE: usize = 64;

/// A set loaded from RDB and not yet decoded.
#[derive(Debug, Clone)]
pub(crate) struct PendingGenericSet {
    raw: Box<[u8]>,
    decoded: std::cell::OnceCell<GenericSet>,
    len: usize,
    max_member_len: usize,
}

impl PendingGenericSet {
    #[must_use]
    pub(crate) fn new(raw: Vec<u8>, len: usize, max_member_len: usize) -> Self {
        Self {
            raw: raw.into_boxed_slice(),
            decoded: std::cell::OnceCell::new(),
            len,
            max_member_len,
        }
    }

    #[must_use]
    pub(crate) fn len(&self) -> usize {
        self.len
    }

    #[must_use]
    pub(crate) fn retained_rdb_string(&self) -> Option<(&[u8], usize, usize)> {
        if self.decoded.get().is_none() {
            Some((&self.raw, self.len, self.max_member_len))
        } else {
            None
        }
    }

    #[inline]
    pub(crate) fn decoded(&self) -> &GenericSet {
        self.decoded
            .get_or_init(|| materialize_pending_set(&self.raw))
    }

    #[inline]
    pub(crate) fn into_decoded(mut self) -> GenericSet {
        self.decoded
            .take()
            .unwrap_or_else(|| materialize_pending_set(&self.raw))
    }

    #[must_use]
    pub(crate) fn inner_heap_bytes(&self) -> usize {
        let mut total = mimalloc_size_class(self.raw.len());
        if let Some(d) = self.decoded.get() {
            total = total.saturating_add(d.allocated_heap_bytes());
        }
        total
    }
}

fn materialize_pending_set(raw: &[u8]) -> GenericSet {
    let (listpack, _) = fr_persist::rdb_decode_string_payload(raw)
        .expect("validated retained set must decode its rdb string");
    let spans = fr_persist::listpack::decode_value_spans(&listpack)
        .expect("validated retained set must decode its listpack");
    let mut stack = [&[][..]; PACKED_MAX_ENTRIES];
    if spans.len() <= PACKED_MAX_ENTRIES {
        for (slot, s) in stack.iter_mut().zip(spans.iter()) {
            *slot = s.as_bytes(&listpack);
        }
        GenericSet::from_unique_str_members(&stack[..spans.len()])
    } else {
        let slices: Vec<&[u8]> = spans.iter().map(|s| s.as_bytes(&listpack)).collect();
        GenericSet::from_unique_str_members(&slices)
    }
}

/// Shared packed-set operations over `(PackedHeader, &[u8])` used by both
/// [`GenericSet`] and `SetValue`.
#[inline]
pub(crate) fn packed_set_iter(header: PackedHeader, data: &[u8]) -> PackedStrSetIter<'_> {
    PackedStrSetIter {
        buf: data,
        pos: 0,
        remaining: usize::from(header.count),
        fixed_elem_len: header.arg0,
    }
}

#[inline]
pub(crate) fn packed_set_contains(header: PackedHeader, data: &[u8], member: &[u8]) -> bool {
    if header.arg0 != PACKED_VARINT_MODE {
        let flen = usize::from(header.arg0);
        if member.len() != flen {
            return false;
        }
        if flen == 0 {
            return header.count > 0;
        }
        let mut pos = 0;
        for _ in 0..header.count {
            if data[pos..pos + flen] == *member {
                return true;
            }
            pos += flen;
        }
        return false;
    }
    packed_set_iter(header, data).any(|m| m == member)
}

#[inline]
pub(crate) fn packed_set_get_index(header: PackedHeader, data: &[u8], idx: usize) -> Option<&[u8]> {
    if idx >= usize::from(header.count) {
        return None;
    }
    if header.arg0 != PACKED_VARINT_MODE {
        let flen = usize::from(header.arg0);
        let start = idx * flen;
        return Some(&data[start..start + flen]);
    }
    packed_set_iter(header, data).nth(idx)
}

pub(crate) fn packed_set_locate(
    header: PackedHeader,
    data: &[u8],
    member: &[u8],
) -> Option<(usize, usize)> {
    if header.arg0 != PACKED_VARINT_MODE {
        let flen = usize::from(header.arg0);
        if member.len() != flen {
            return None;
        }
        if flen == 0 {
            return (header.count > 0).then_some((0, 0));
        }
        let mut pos = 0;
        for _ in 0..header.count {
            if data[pos..pos + flen] == *member {
                return Some((pos, pos + flen));
            }
            pos += flen;
        }
        return None;
    }
    let mut pos = 0;
    while pos < data.len() {
        let (mlen, data_start) = read_varint(data, pos);
        let data_end = data_start + mlen;
        if data[data_start..data_end] == *member {
            return Some((pos, data_end));
        }
        pos = data_end;
    }
    None
}

pub(crate) fn packed_set_bounds(
    header: PackedHeader,
    data: &[u8],
    idx: usize,
) -> Option<(usize, usize, usize)> {
    if idx >= usize::from(header.count) {
        return None;
    }
    if header.arg0 != PACKED_VARINT_MODE {
        let flen = usize::from(header.arg0);
        let start = idx * flen;
        return Some((start, start, start + flen));
    }
    let mut pos = 0;
    for _ in 0..idx {
        let (mlen, ds) = read_varint(data, pos);
        pos = ds + mlen;
    }
    let (mlen, ds) = read_varint(data, pos);
    Some((pos, ds, ds + mlen))
}

pub(crate) fn packed_set_to_varint_bytes(header: PackedHeader, data: &[u8]) -> Vec<u8> {
    if header.arg0 == PACKED_VARINT_MODE {
        return data.to_vec();
    }
    let flen = usize::from(header.arg0);
    let count = usize::from(header.count);
    let mut out = Vec::with_capacity(data.len() + count);
    let mut pos = 0;
    for _ in 0..count {
        write_varint(&mut out, flen);
        out.extend_from_slice(&data[pos..pos + flen]);
        pos += flen;
    }
    out
}

/// Owned representation extracted from a [`GenericSet`] when moving into `SetValue`.
pub(crate) enum GenericSetOwned {
    Empty,
    Packed {
        header: PackedHeader,
        payload_bytes: usize,
        data: Vec<u8>,
    },
    Hash(Box<CompactStrSet>),
    Pending(Box<PendingGenericSet>),
}

enum GenericSetView<'a> {
    Empty,
    Packed {
        header: PackedHeader,
        data: &'a [u8],
        payload_bytes: usize,
    },
    Hash(&'a CompactStrSet),
    Pending(&'a PendingGenericSet),
}

enum GenericSetViewMut<'a> {
    Empty,
    PackedSlab {
        header: &'a mut PackedHeader,
        data: &'a mut [u8],
    },
    Fallback(&'a mut FallbackPacked),
    Hash(&'a mut CompactStrSet),
    Pending,
}

trait GenericSetStorage: std::fmt::Debug + Send {
    fn view(&self) -> GenericSetView<'_>;
    fn view_mut(&mut self) -> GenericSetViewMut<'_>;
    fn clone_boxed(&self) -> Box<dyn GenericSetStorage>;
    fn allocated_heap_bytes(&self) -> usize;
    fn into_owned(self: Box<Self>) -> GenericSetOwned;
}

impl GenericSetStorage for EmptySlab {
    #[inline]
    fn view(&self) -> GenericSetView<'_> {
        GenericSetView::Empty
    }
    #[inline]
    fn view_mut(&mut self) -> GenericSetViewMut<'_> {
        GenericSetViewMut::Empty
    }
    fn clone_boxed(&self) -> Box<dyn GenericSetStorage> {
        Box::new(EmptySlab)
    }
    #[inline]
    fn allocated_heap_bytes(&self) -> usize {
        0
    }
    fn into_owned(self: Box<Self>) -> GenericSetOwned {
        GenericSetOwned::Empty
    }
}

impl<const N: usize> GenericSetStorage for PackedSlab<N> {
    #[inline]
    fn view(&self) -> GenericSetView<'_> {
        GenericSetView::Packed {
            header: self.header,
            data: &self.data[..usize::from(self.header.byte_len)],
            payload_bytes: usize::from(self.header.aux),
        }
    }
    #[inline]
    fn view_mut(&mut self) -> GenericSetViewMut<'_> {
        GenericSetViewMut::PackedSlab {
            header: &mut self.header,
            data: &mut self.data,
        }
    }
    fn clone_boxed(&self) -> Box<dyn GenericSetStorage> {
        Box::new(*self)
    }
    #[inline]
    fn allocated_heap_bytes(&self) -> usize {
        mimalloc_size_class(std::mem::size_of::<Self>())
    }
    fn into_owned(self: Box<Self>) -> GenericSetOwned {
        GenericSetOwned::Packed {
            header: self.header,
            payload_bytes: usize::from(self.header.aux),
            data: self.data[..usize::from(self.header.byte_len)].to_vec(),
        }
    }
}

impl GenericSetStorage for FallbackPacked {
    #[inline]
    fn view(&self) -> GenericSetView<'_> {
        GenericSetView::Packed {
            header: self.header,
            data: &self.data,
            payload_bytes: self.total_payload_bytes,
        }
    }
    #[inline]
    fn view_mut(&mut self) -> GenericSetViewMut<'_> {
        GenericSetViewMut::Fallback(self)
    }
    fn clone_boxed(&self) -> Box<dyn GenericSetStorage> {
        Box::new(self.clone())
    }
    #[inline]
    fn allocated_heap_bytes(&self) -> usize {
        mimalloc_size_class(std::mem::size_of::<Self>())
            .saturating_add(mimalloc_size_class(self.data.capacity()))
    }
    fn into_owned(self: Box<Self>) -> GenericSetOwned {
        GenericSetOwned::Packed {
            header: self.header,
            payload_bytes: self.total_payload_bytes,
            data: self.data,
        }
    }
}

impl GenericSetStorage for CompactStrSet {
    #[inline]
    fn view(&self) -> GenericSetView<'_> {
        GenericSetView::Hash(self)
    }
    #[inline]
    fn view_mut(&mut self) -> GenericSetViewMut<'_> {
        GenericSetViewMut::Hash(self)
    }
    fn clone_boxed(&self) -> Box<dyn GenericSetStorage> {
        Box::new(self.clone())
    }
    #[inline]
    fn allocated_heap_bytes(&self) -> usize {
        mimalloc_size_class(std::mem::size_of::<Self>()).saturating_add(self.inner_heap_bytes())
    }
    fn into_owned(self: Box<Self>) -> GenericSetOwned {
        GenericSetOwned::Hash(self)
    }
}

impl GenericSetStorage for PendingGenericSet {
    #[inline]
    fn view(&self) -> GenericSetView<'_> {
        GenericSetView::Pending(self)
    }
    #[inline]
    fn view_mut(&mut self) -> GenericSetViewMut<'_> {
        GenericSetViewMut::Pending
    }
    fn clone_boxed(&self) -> Box<dyn GenericSetStorage> {
        Box::new(self.clone())
    }
    #[inline]
    fn allocated_heap_bytes(&self) -> usize {
        mimalloc_size_class(std::mem::size_of::<Self>()).saturating_add(self.inner_heap_bytes())
    }
    fn into_owned(self: Box<Self>) -> GenericSetOwned {
        GenericSetOwned::Pending(self)
    }
}

define_packed_slab_allocator!(alloc_generic_set_packed_slab, GenericSetStorage);

/// Inspect a unique slice of small members (`<= PACKED_MAX_ENTRIES`, each
/// `<= PACKED_MAX_VALUE`) and compute `(needed_bytes, PackedHeader, payload_bytes, all_fixed)`.
pub(crate) fn plan_packed_set_members<M: AsRef<[u8]>>(
    members: &[M],
) -> (usize, PackedHeader, usize, bool) {
    let first_len = members[0].as_ref().len();
    let mut all_fixed = first_len <= PACKED_MAX_VALUE;
    let mut payload_bytes = 0_usize;
    let mut varint_bytes = 0_usize;
    for m in members {
        let len = m.as_ref().len();
        if len != first_len {
            all_fixed = false;
        }
        payload_bytes += len;
        varint_bytes += varint_len(len) + len;
    }
    let count = u16::try_from(members.len()).unwrap_or(u16::MAX);
    if all_fixed && payload_bytes <= MAX_PACKED_SLAB_DATA {
        (
            payload_bytes,
            PackedHeader {
                byte_len: payload_bytes as u16,
                count,
                arg0: first_len as u8,
                arg1: 0,
                aux: payload_bytes as u16,
            },
            payload_bytes,
            true,
        )
    } else {
        (
            varint_bytes,
            PackedHeader {
                byte_len: u16::try_from(varint_bytes).unwrap_or(u16::MAX),
                count,
                arg0: PACKED_VARINT_MODE,
                arg1: 0,
                aux: u16::try_from(payload_bytes).unwrap_or(u16::MAX),
            },
            payload_bytes,
            false,
        )
    }
}

pub(crate) fn fill_packed_set_members<M: AsRef<[u8]>>(
    dst: &mut [u8],
    members: &[M],
    all_fixed: bool,
) {
    let mut pos = 0;
    if all_fixed {
        for m in members {
            let b = m.as_ref();
            dst[pos..pos + b.len()].copy_from_slice(b);
            pos += b.len();
        }
    } else {
        for m in members {
            let b = m.as_ref();
            pos = write_varint_into(dst, pos, b.len());
            dst[pos..pos + b.len()].copy_from_slice(b);
            pos += b.len();
        }
    }
}

fn build_packed_generic_set_storage<M: AsRef<[u8]>>(members: &[M]) -> Box<dyn GenericSetStorage> {
    if members.is_empty() {
        return Box::new(EmptySlab);
    }
    let (needed, header, payload_bytes, all_fixed) = plan_packed_set_members(members);
    alloc_generic_set_packed_slab(needed, header, payload_bytes, |dst| {
        fill_packed_set_members(dst, members, all_fixed);
    })
}

/// Single-indirection 16-byte generic string set (`Box<dyn GenericSetStorage>`).
pub struct GenericSet(Box<dyn GenericSetStorage>);

const _: () = assert!(
    std::mem::size_of::<GenericSet>() == 16,
    "GenericSet must be a 16-byte single-indirection handle"
);

impl Clone for GenericSet {
    fn clone(&self) -> Self {
        Self(self.0.clone_boxed())
    }
}

impl std::fmt::Debug for GenericSet {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.0.view() {
            GenericSetView::Empty => f.write_str("GenericSet::Packed(empty)"),
            GenericSetView::Packed { header, .. } => f
                .debug_struct("GenericSet::Packed")
                .field("len", &header.count)
                .field("byte_len", &header.byte_len)
                .field("fixed_elem_len", &header.arg0)
                .finish(),
            GenericSetView::Hash(h) => f.debug_tuple("GenericSet::Hash").field(h).finish(),
            GenericSetView::Pending(p) => f.debug_tuple("GenericSet::Pending").field(p).finish(),
        }
    }
}

impl Default for GenericSet {
    fn default() -> Self {
        Self(Box::new(EmptySlab))
    }
}

impl GenericSet {
    #[must_use]
    pub(crate) fn into_owned_parts(self) -> GenericSetOwned {
        self.0.into_owned()
    }

    #[must_use]
    #[inline]
    pub fn allocated_heap_bytes(&self) -> usize {
        self.0.allocated_heap_bytes()
    }

    fn materialize_pending(&mut self) {
        if matches!(self.0.view(), GenericSetView::Pending(_)) {
            let old = std::mem::replace(&mut self.0, Box::new(EmptySlab));
            if let GenericSetOwned::Pending(p) = old.into_owned() {
                *self = p.into_decoded();
            }
        }
    }

    #[must_use]
    pub fn pending(raw: Vec<u8>, len: usize, max_member_len: usize) -> Self {
        Self(Box::new(PendingGenericSet::new(raw, len, max_member_len)))
    }

    #[must_use]
    pub fn is_packed_storage(&self) -> bool {
        match self.0.view() {
            GenericSetView::Empty | GenericSetView::Packed { .. } => true,
            GenericSetView::Hash(_) => false,
            GenericSetView::Pending(p) => {
                if p.decoded.get().is_none() {
                    true
                } else {
                    p.decoded().is_packed_storage()
                }
            }
        }
    }

    #[must_use]
    pub fn shape_lands_packed(member_count: usize, max_member_len: usize) -> bool {
        member_count <= PACKED_MAX_ENTRIES && max_member_len <= PACKED_MAX_VALUE
    }

    #[doc(hidden)]
    #[must_use]
    pub fn unpresized_hash_for_bench() -> Self {
        Self(Box::new(CompactStrSet::new()))
    }

    #[must_use]
    pub fn retained_rdb_string(&self) -> Option<(&[u8], usize, usize)> {
        match self.0.view() {
            GenericSetView::Pending(p) => p.retained_rdb_string(),
            _ => None,
        }
    }

    #[must_use]
    pub fn with_capacity_and_hasher(n: usize, _hasher: foldhash::quality::RandomState) -> Self {
        if n > PACKED_MAX_ENTRIES {
            Self(Box::new(CompactStrSet::with_capacity(n, 0)))
        } else {
            Self::default()
        }
    }

    pub(crate) fn shrink_to_fit(&mut self) {
        self.materialize_pending();
        if let GenericSetViewMut::Hash(h) = self.0.view_mut() {
            h.shrink_to_fit();
        }
    }

    #[must_use]
    pub fn try_from_str_members_hash_dedup<M: AsRef<[u8]>>(members: &[M]) -> Option<(Self, u64)> {
        if members.len() <= PACKED_MAX_ENTRIES {
            return None;
        }
        let bytes: usize = members.iter().map(|m| m.as_ref().len() + 2).sum();
        let mut h = CompactStrSet::with_capacity(members.len(), bytes);
        let mut added = 0_u64;
        for m in members {
            if h.insert(m.as_ref()) {
                added += 1;
            }
        }
        Some((Self(Box::new(h)), added))
    }

    #[must_use]
    pub fn len(&self) -> usize {
        match self.0.view() {
            GenericSetView::Empty => 0,
            GenericSetView::Packed { header, .. } => usize::from(header.count),
            GenericSetView::Hash(h) => h.len(),
            GenericSetView::Pending(p) => p.len(),
        }
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    #[must_use]
    #[inline]
    pub fn contains(&self, member: &[u8]) -> bool {
        match self.0.view() {
            GenericSetView::Empty => false,
            GenericSetView::Packed { header, data, .. } => {
                packed_set_contains(header, data, member)
            }
            GenericSetView::Hash(h) => h.contains(member),
            GenericSetView::Pending(p) => p.decoded().contains(member),
        }
    }

    #[inline]
    pub fn for_each_contains<M: AsRef<[u8]>>(&self, members: &[M], mut f: impl FnMut(bool)) {
        match self.0.view() {
            GenericSetView::Empty => {
                for _ in members {
                    f(false);
                }
            }
            GenericSetView::Packed { header, data, .. } => {
                for m in members {
                    f(packed_set_contains(header, data, m.as_ref()));
                }
            }
            GenericSetView::Hash(h) => h.for_each_contains(members, f),
            GenericSetView::Pending(p) => p.decoded().for_each_contains(members, f),
        }
    }

    #[must_use]
    pub fn get_index(&self, idx: usize) -> Option<&[u8]> {
        match self.0.view() {
            GenericSetView::Empty => None,
            GenericSetView::Packed { header, data, .. } => packed_set_get_index(header, data, idx),
            GenericSetView::Hash(h) => h.get_index(idx),
            GenericSetView::Pending(p) => p.decoded().get_index(idx),
        }
    }

    fn promote(&mut self) {
        self.materialize_pending();
        let promoted = match self.0.view() {
            GenericSetView::Empty => CompactStrSet::new(),
            GenericSetView::Packed { header, data, .. } => {
                let mut h = CompactStrSet::new();
                for m in packed_set_iter(header, data) {
                    h.insert(m);
                }
                h
            }
            GenericSetView::Hash(_) | GenericSetView::Pending(_) => return,
        };
        self.0 = Box::new(promoted);
    }

    pub fn insert(&mut self, member: Vec<u8>) -> bool {
        self.insert_borrowed(&member)
    }

    pub fn insert_borrowed(&mut self, member: &[u8]) -> bool {
        self.materialize_pending();
        if let GenericSetViewMut::Hash(h) = self.0.view_mut() {
            return h.insert(member);
        }
        if matches!(self.0.view(), GenericSetView::Empty) {
            if member.len() > PACKED_MAX_VALUE {
                let mut h = CompactStrSet::new();
                h.insert(member);
                self.0 = Box::new(h);
                return true;
            }
            self.0 = build_packed_generic_set_storage(&[member]);
            return true;
        }

        enum Action {
            Done(bool),
            PromoteAndInsert,
            ReallocFixed,
            ReallocVarint {
                new_buf: Vec<u8>,
                new_count: u16,
                new_payload_bytes: usize,
            },
        }

        let action = match self.0.view_mut() {
            GenericSetViewMut::PackedSlab { header, data } => {
                let active_len = usize::from(header.byte_len);
                if packed_set_contains(*header, &data[..active_len], member) {
                    Action::Done(false)
                } else if usize::from(header.count) >= PACKED_MAX_ENTRIES
                    || member.len() > PACKED_MAX_VALUE
                {
                    Action::PromoteAndInsert
                } else if header.arg0 != PACKED_VARINT_MODE
                    && member.len() == usize::from(header.arg0)
                {
                    let new_active = active_len + member.len();
                    if new_active <= data.len() {
                        data[active_len..new_active].copy_from_slice(member);
                        header.byte_len = new_active as u16;
                        header.count += 1;
                        header.aux += member.len() as u16;
                        Action::Done(true)
                    } else {
                        Action::ReallocFixed
                    }
                } else if header.arg0 == PACKED_VARINT_MODE {
                    let (prefix, plen) = encode_varint_array(member.len());
                    let new_active = active_len + plen + member.len();
                    let new_payload_bytes = usize::from(header.aux) + member.len();
                    if new_active <= data.len() && new_payload_bytes <= usize::from(u16::MAX) {
                        data[active_len..active_len + plen].copy_from_slice(&prefix[..plen]);
                        data[active_len + plen..new_active].copy_from_slice(member);
                        header.byte_len = new_active as u16;
                        header.count += 1;
                        header.aux = new_payload_bytes as u16;
                        Action::Done(true)
                    } else {
                        let mut new_buf = Vec::with_capacity(new_active);
                        new_buf.extend_from_slice(&data[..active_len]);
                        new_buf.extend_from_slice(&prefix[..plen]);
                        new_buf.extend_from_slice(member);
                        Action::ReallocVarint {
                            new_buf,
                            new_count: header.count + 1,
                            new_payload_bytes,
                        }
                    }
                } else {
                    let mut new_buf = packed_set_to_varint_bytes(*header, &data[..active_len]);
                    write_varint(&mut new_buf, member.len());
                    new_buf.extend_from_slice(member);
                    let new_payload_bytes = usize::from(header.aux) + member.len();
                    Action::ReallocVarint {
                        new_buf,
                        new_count: header.count + 1,
                        new_payload_bytes,
                    }
                }
            }
            GenericSetViewMut::Fallback(fb) => {
                if packed_set_contains(fb.header, &fb.data, member) {
                    Action::Done(false)
                } else if usize::from(fb.header.count) >= PACKED_MAX_ENTRIES
                    || member.len() > PACKED_MAX_VALUE
                {
                    Action::PromoteAndInsert
                } else {
                    write_varint(&mut fb.data, member.len());
                    fb.data.extend_from_slice(member);
                    fb.header.count += 1;
                    fb.total_payload_bytes += member.len();
                    fb.header.byte_len = u16::try_from(fb.data.len()).unwrap_or(u16::MAX);
                    fb.header.aux = u16::try_from(fb.total_payload_bytes).unwrap_or(u16::MAX);
                    Action::Done(true)
                }
            }
            _ => unreachable!(),
        };

        match action {
            Action::Done(added) => added,
            Action::PromoteAndInsert => {
                self.promote();
                let GenericSetViewMut::Hash(h) = self.0.view_mut() else {
                    unreachable!();
                };
                h.insert(member)
            }
            Action::ReallocFixed => {
                let GenericSetView::Packed { header, data, .. } = self.0.view() else {
                    unreachable!();
                };
                let new_len = data.len() + member.len();
                let new_payload = usize::from(header.aux) + member.len();
                let new_header = PackedHeader {
                    byte_len: u16::try_from(new_len).unwrap_or(u16::MAX),
                    count: header.count + 1,
                    arg0: header.arg0,
                    arg1: 0,
                    aux: u16::try_from(new_payload).unwrap_or(u16::MAX),
                };
                self.0 = alloc_generic_set_packed_slab(new_len, new_header, new_payload, |dst| {
                    dst[..data.len()].copy_from_slice(data);
                    dst[data.len()..].copy_from_slice(member);
                });
                true
            }
            Action::ReallocVarint {
                new_buf,
                new_count,
                new_payload_bytes,
            } => {
                let new_header = PackedHeader {
                    byte_len: u16::try_from(new_buf.len()).unwrap_or(u16::MAX),
                    count: new_count,
                    arg0: PACKED_VARINT_MODE,
                    arg1: 0,
                    aux: u16::try_from(new_payload_bytes).unwrap_or(u16::MAX),
                };
                self.0 = alloc_generic_set_packed_slab(
                    new_buf.len(),
                    new_header,
                    new_payload_bytes,
                    |dst| dst.copy_from_slice(&new_buf),
                );
                true
            }
        }
    }

    #[must_use]
    pub fn from_unique_str_members_with_shape<M: AsRef<[u8]>>(
        members: &[M],
        max_member_len: usize,
        total_member_bytes: usize,
    ) -> Self {
        let packed = members.len() <= PACKED_MAX_ENTRIES && max_member_len <= PACKED_MAX_VALUE;
        if packed {
            Self(build_packed_generic_set_storage(members))
        } else {
            let bytes = total_member_bytes + members.len() * (varint_len(max_member_len) + 1);
            let mut h = CompactStrSet::with_capacity(members.len(), bytes);
            for m in members {
                h.insert(m.as_ref());
            }
            Self(Box::new(h))
        }
    }

    #[must_use]
    pub fn from_unique_str_iter_with_shape<'a>(
        member_count: usize,
        max_member_len: usize,
        total_member_bytes: usize,
        members: impl IntoIterator<Item = &'a [u8]>,
    ) -> Self {
        let packed = member_count <= PACKED_MAX_ENTRIES && max_member_len <= PACKED_MAX_VALUE;
        if packed {
            let mut stack = [&[][..]; PACKED_MAX_ENTRIES];
            let mut n = 0_usize;
            for m in members {
                if n < PACKED_MAX_ENTRIES {
                    stack[n] = m;
                }
                n += 1;
            }
            debug_assert!(n <= PACKED_MAX_ENTRIES);
            Self(build_packed_generic_set_storage(
                &stack[..n.min(PACKED_MAX_ENTRIES)],
            ))
        } else {
            let bytes = total_member_bytes + member_count * (varint_len(max_member_len) + 1);
            let mut h = CompactStrSet::with_capacity(member_count, bytes);
            for m in members {
                h.insert(m);
            }
            Self(Box::new(h))
        }
    }

    #[must_use]
    pub fn from_unique_str_members<M: AsRef<[u8]>>(members: &[M]) -> Self {
        let n = members.len();
        let mut packed = n <= PACKED_MAX_ENTRIES;
        let mut payload_bytes = 0_usize;
        for m in members {
            let len = m.as_ref().len();
            packed &= len <= PACKED_MAX_VALUE;
            payload_bytes += len;
        }
        if packed {
            Self(build_packed_generic_set_storage(members))
        } else {
            let mut h = CompactStrSet::with_capacity(n, payload_bytes + n * 2);
            for m in members {
                h.insert(m.as_ref());
            }
            Self(Box::new(h))
        }
    }

    pub fn shift_remove(&mut self, member: &[u8]) -> bool {
        self.materialize_pending();
        let mut became_empty = false;
        let removed = match self.0.view_mut() {
            GenericSetViewMut::Empty => false,
            GenericSetViewMut::Hash(h) => h.shift_remove(member),
            GenericSetViewMut::PackedSlab { header, data } => {
                let active_len = usize::from(header.byte_len);
                if let Some((start, end)) = packed_set_locate(*header, &data[..active_len], member)
                {
                    data.copy_within(end..active_len, start);
                    header.byte_len = (active_len - (end - start)) as u16;
                    header.count -= 1;
                    header.aux = header.aux.saturating_sub(member.len() as u16);
                    if header.count == 0 {
                        became_empty = true;
                    }
                    true
                } else {
                    false
                }
            }
            GenericSetViewMut::Fallback(fb) => {
                if let Some((start, end)) = packed_set_locate(fb.header, &fb.data, member) {
                    fb.data.drain(start..end);
                    fb.header.count -= 1;
                    fb.total_payload_bytes = fb.total_payload_bytes.saturating_sub(member.len());
                    fb.header.byte_len = u16::try_from(fb.data.len()).unwrap_or(u16::MAX);
                    fb.header.aux = u16::try_from(fb.total_payload_bytes).unwrap_or(u16::MAX);
                    if fb.header.count == 0 {
                        became_empty = true;
                    }
                    true
                } else {
                    false
                }
            }
            GenericSetViewMut::Pending => unreachable!(),
        };
        if became_empty {
            self.0 = Box::new(EmptySlab);
        }
        removed
    }

    pub fn pop_index(&mut self, idx: usize) -> Option<Vec<u8>> {
        self.pop_index_with(idx, |m| m.map(<[u8]>::to_vec))
    }

    pub fn pop_index_with<R>(&mut self, idx: usize, f: impl FnOnce(Option<&[u8]>) -> R) -> R {
        self.materialize_pending();
        let mut became_empty = false;
        let out = match self.0.view_mut() {
            GenericSetViewMut::Empty => return f(None),
            GenericSetViewMut::Hash(h) => {
                let member = h.swap_remove_index(idx);
                return f(member.as_deref());
            }
            GenericSetViewMut::PackedSlab { header, data } => {
                let active_len = usize::from(header.byte_len);
                let Some((rs, ds, de)) = packed_set_bounds(*header, &data[..active_len], idx)
                else {
                    return f(None);
                };
                let mlen = de - ds;
                let out = f(Some(&data[ds..de]));
                data.copy_within(de..active_len, rs);
                header.byte_len = (active_len - (de - rs)) as u16;
                header.count -= 1;
                header.aux = header.aux.saturating_sub(mlen as u16);
                if header.count == 0 {
                    became_empty = true;
                }
                out
            }
            GenericSetViewMut::Fallback(fb) => {
                let Some((rs, ds, de)) = packed_set_bounds(fb.header, &fb.data, idx) else {
                    return f(None);
                };
                let mlen = de - ds;
                let out = f(Some(&fb.data[ds..de]));
                fb.data.drain(rs..de);
                fb.header.count -= 1;
                fb.total_payload_bytes = fb.total_payload_bytes.saturating_sub(mlen);
                fb.header.byte_len = u16::try_from(fb.data.len()).unwrap_or(u16::MAX);
                fb.header.aux = u16::try_from(fb.total_payload_bytes).unwrap_or(u16::MAX);
                if fb.header.count == 0 {
                    became_empty = true;
                }
                out
            }
            GenericSetViewMut::Pending => unreachable!(),
        };
        if became_empty {
            self.0 = Box::new(EmptySlab);
        }
        out
    }

    pub fn swap_remove(&mut self, member: &[u8]) -> bool {
        self.materialize_pending();
        if let GenericSetViewMut::Hash(h) = self.0.view_mut() {
            return h.swap_remove(member);
        }
        self.shift_remove(member)
    }

    pub fn retain(&mut self, mut keep: impl FnMut(&[u8]) -> bool) {
        self.materialize_pending();
        if let GenericSetViewMut::Hash(h) = self.0.view_mut() {
            h.retain(keep);
            return;
        }
        let survivors: Vec<Vec<u8>> = self
            .iter()
            .filter(|m| keep(m))
            .map(<[u8]>::to_vec)
            .collect();
        self.0 = build_packed_generic_set_storage(&survivors);
    }

    #[must_use]
    pub fn iter(&self) -> GenericSetIter<'_> {
        match self.0.view() {
            GenericSetView::Empty => GenericSetIter::Packed(PackedStrSetIter {
                buf: &[],
                pos: 0,
                remaining: 0,
                fixed_elem_len: PACKED_VARINT_MODE,
            }),
            GenericSetView::Packed { header, data, .. } => {
                GenericSetIter::Packed(packed_set_iter(header, data))
            }
            GenericSetView::Hash(h) => GenericSetIter::Hash(h.iter()),
            GenericSetView::Pending(p) => p.decoded().iter(),
        }
    }

    #[must_use]
    pub fn packed_total_bytes(&self) -> Option<usize> {
        match self.0.view() {
            GenericSetView::Empty => Some(0),
            GenericSetView::Packed { payload_bytes, .. } => Some(payload_bytes),
            GenericSetView::Hash(_) | GenericSetView::Pending(_) => None,
        }
    }
}

/// Set equality is order-independent (matches `IndexSet`'s `PartialEq`), so a
/// Packed and a Hash set with the same members compare equal.
impl PartialEq for GenericSet {
    fn eq(&self, other: &Self) -> bool {
        self.len() == other.len() && self.iter().all(|m| other.contains(m))
    }
}
impl Eq for GenericSet {}

impl FromIterator<Vec<u8>> for GenericSet {
    fn from_iter<I: IntoIterator<Item = Vec<u8>>>(iter: I) -> Self {
        let mut s = GenericSet::default();
        for m in iter {
            s.insert(m);
        }
        s
    }
}

impl IntoIterator for GenericSet {
    type Item = Vec<u8>;
    type IntoIter = std::vec::IntoIter<Vec<u8>>;
    fn into_iter(self) -> Self::IntoIter {
        let owned: Vec<Vec<u8>> = self.iter().map(<[u8]>::to_vec).collect();
        owned.into_iter()
    }
}

/// Borrowing iterator over a `GenericSet`'s members in insertion order.
pub enum GenericSetIter<'a> {
    Packed(PackedStrSetIter<'a>),
    Hash(CompactStrSetIter<'a>),
}

impl<'a> Iterator for GenericSetIter<'a> {
    type Item = &'a [u8];
    // (BlackThrush 2026-08-26) `#[inline(always)]`, not `#[inline]`: once per
    // ELEMENT on the RDB path; the plain hint is declined at this body size
    // (9d7be9b44).
    #[inline(always)]
    fn next(&mut self) -> Option<&'a [u8]> {
        match self {
            GenericSetIter::Packed(it) => it.next(),
            GenericSetIter::Hash(it) => it.next(),
        }
    }

    #[inline]
    fn size_hint(&self) -> (usize, Option<usize>) {
        match self {
            GenericSetIter::Packed(it) => it.size_hint(),
            GenericSetIter::Hash(it) => it.size_hint(),
        }
    }
}

impl<'a> ExactSizeIterator for GenericSetIter<'a> {}

// `HashFieldBytes` / `FieldHashTable` (the former inline-or-heap IndexMap backing
// for the Hash variant) were superseded by `CompactFieldMap` (frankenredis-ideww).

/// An immutable RDB hash listpack plus a bounded open-addressed field index.
///
/// RDB `HASH_LISTPACK` values already arrive as one contiguous allocation. Rebuilding
/// them into `PackedStrMap` copied every field and value into a second arena before
/// freeing the source blob. This representation keeps that blob and indexes the
/// field spans directly. The table is deliberately bounded by the configured
/// listpack entry ceiling; a tag collision is never trusted without an exact byte
/// comparison, so an absent field cannot resolve to an unrelated value.
/// The decoded half: the listpack payload, its span index, and the field slot
/// table. Built eagerly by RESTORE, LAZILY by the RDB-file loader.
#[derive(Clone, Debug)]
struct VerbatimListpackHashDecoded {
    bytes: Vec<u8>,
    entries: Vec<ListpackValueSpan>,
    /// Zero is empty; a non-zero slot stores `pair_index + 1`.
    /// Built lazily on the first point lookup (`get`) for `pending` hashes so
    /// sequential reads (`HGETALL`/`HKEYS`/`HVALS`/`HSCAN`) and first-write
    /// materialization (`materialize_listpack`) skip both the slot-table heap
    /// allocation and per-field FNV-1a hashing. (frankenredis-33832)
    slots: std::cell::OnceCell<Box<[u32]>>,
}

impl VerbatimListpackHashDecoded {
    fn slots(&self) -> &[u32] {
        self.slots.get_or_init(|| {
            let pair_count = self.entries.len() / 2;
            let slot_capacity = VerbatimListpackHash::slot_capacity(pair_count)
                .expect("pair count bounded by the threshold");
            let mut slots = vec![0_u32; slot_capacity];
            let mask = slot_capacity - 1;
            for pair_index in 0..pair_count {
                let field = self.entries[pair_index * 2].as_bytes(&self.bytes);
                let mut slot = (VerbatimListpackHash::field_hash(field) as usize) & mask;
                while slots[slot] != 0 {
                    slot = (slot + 1) & mask;
                }
                slots[slot] = u32::try_from(pair_index + 1).expect("bounded by the threshold");
            }
            slots.into_boxed_slice()
        })
    }
}

#[derive(Clone, Debug)]
pub struct VerbatimListpackHash {
    /// The RDB-ENCODED string (length prefix, LZF framing and all) while this hash
    /// has been loaded from an RDB FILE and not yet read. `None` once decoded, and
    /// `None` from the start for the eager RESTORE constructor.
    raw: Option<Box<[u8]>>,
    /// Pair count, known without decoding. Answers `len()` from the header, which is
    /// load-bearing: the store asks a value its length while STORING it and again on
    /// the save side's encoding check, and routing that through the materialiser has
    /// now silently nullified this lever three times (streams `9e8536f11`, zset
    /// `3f6e8c0b9`, set `f8fa7dd6c`).
    len: usize,
    /// Longest ENTRY in bytes, fields and values alike -- the threshold predicate
    /// `try_from_rdb` applies. Carried so a SAVE can re-emit the record's own shape
    /// honestly instead of a placeholder, and so the threshold re-check is O(1).
    max_entry_len: usize,
    decoded: std::cell::OnceCell<VerbatimListpackHashDecoded>,
}

impl VerbatimListpackHash {
    #[must_use]
    pub fn inner_heap_bytes(&self) -> usize {
        let mut bytes = self
            .raw
            .as_ref()
            .map_or(0, |r| mimalloc_size_class(r.len()));
        if let Some(d) = self.decoded.get() {
            bytes = bytes
                .saturating_add(mimalloc_size_class(d.bytes.capacity()))
                .saturating_add(mimalloc_size_class(
                    d.entries
                        .capacity()
                        .saturating_mul(std::mem::size_of::<ListpackValueSpan>()),
                ));
            if let Some(slots) = d.slots.get() {
                bytes = bytes.saturating_add(mimalloc_size_class(
                    slots.len().saturating_mul(std::mem::size_of::<u32>()),
                ));
            }
        }
        bytes
    }

    fn field_hash(field: &[u8]) -> u64 {
        // The table is bounded by the configured small-hash ceiling, so even a
        // deliberately colliding payload has bounded work. The final byte compare
        // below remains mandatory for absent-field safety.
        let mut hash = 0xcbf2_9ce4_8422_2325_u64;
        for &byte in field {
            hash ^= u64::from(byte);
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
        hash
    }

    fn slot_capacity(pair_count: usize) -> Option<usize> {
        pair_count
            .checked_mul(2)?
            .max(2)
            .checked_next_power_of_two()
    }

    /// Retain a valid, unique RDB hash listpack without re-packing its payload.
    ///
    /// The inner `Err` returns the unchanged blob for the normal rebuild path:
    /// either the value would not remain listpack-encoded under the live
    /// thresholds, or duplicate fields need RDB-load's existing last-wins
    /// handling. Invalid listpacks remain errors rather than becoming a deferred
    /// failure.
    pub fn try_from_rdb(
        bytes: Vec<u8>,
        max_entries: usize,
        max_value: usize,
    ) -> Result<Result<Self, Vec<u8>>, fr_persist::listpack::ListpackError> {
        let entries = fr_persist::listpack::decode_value_spans(&bytes)?;
        if !entries.len().is_multiple_of(2) {
            return Ok(Err(bytes));
        }
        let pair_count = entries.len() / 2;
        if pair_count == 0
            || pair_count > max_entries
            || entries.iter().any(|entry| entry.byte_len() > max_value)
        {
            return Ok(Err(bytes));
        }
        let Some(slot_capacity) = Self::slot_capacity(pair_count) else {
            return Ok(Err(bytes));
        };
        let mut slots = vec![0_u32; slot_capacity];
        let mask = slot_capacity - 1;
        for pair_index in 0..pair_count {
            let field = entries[pair_index * 2].as_bytes(&bytes);
            let mut slot = (Self::field_hash(field) as usize) & mask;
            loop {
                let occupant = slots[slot];
                if occupant == 0 {
                    let Ok(index) = u32::try_from(pair_index + 1) else {
                        return Ok(Err(bytes));
                    };
                    slots[slot] = index;
                    break;
                }
                let existing = entries[(occupant as usize - 1) * 2].as_bytes(&bytes);
                if existing == field {
                    // RDB load's duplicate behavior is last-wins. Retaining the
                    // first listpack span would silently change that contract, so
                    // keep the established materializing route for this case.
                    return Ok(Err(bytes));
                }
                slot = (slot + 1) & mask;
            }
        }
        let decoded = std::cell::OnceCell::new();
        let len = entries.len() / 2;
        let max_entry_len = entries
            .iter()
            .map(ListpackValueSpan::byte_len)
            .max()
            .unwrap_or(0);
        let slots_cell = std::cell::OnceCell::new();
        let _ = slots_cell.set(slots.into_boxed_slice());
        let _ = decoded.set(VerbatimListpackHashDecoded {
            bytes,
            entries,
            slots: slots_cell,
        });
        Ok(Ok(Self {
            raw: None,
            len,
            max_entry_len,
            decoded,
        }))
    }

    /// Retain an RDB-encoded hash listpack string UNDECODED.
    ///
    /// CALLER CONTRACT: `listpack::hash_listpack_shape` must already have accepted the
    /// decompressed payload and reported no repeated field, and the caller must have
    /// checked `pair_count` / `max_entry_len` against the live listpack thresholds --
    /// i.e. everything [`Self::try_from_rdb`] would have declined on. See
    /// [`Self::decoded`].
    #[must_use]
    pub fn pending(raw: Vec<u8>, pair_count: usize, max_entry_len: usize) -> Self {
        Self {
            raw: Some(raw.into_boxed_slice()),
            len: pair_count,
            max_entry_len,
            decoded: std::cell::OnceCell::new(),
        }
    }

    /// The retained RDB string, when this hash has not been read yet.
    ///
    /// `None` once anything has read it, so a `Some` here means the pairs are exactly as
    /// the record spelled them. Returns `(raw, pair_count, max_entry_len)`, the last two so
    /// a caller can re-check thresholds in O(1) and re-emit the record's own shape. Borrowed
    /// without heap allocation or copying.
    #[must_use]
    pub fn retained_rdb_string(&self) -> Option<(&[u8], usize, usize)> {
        if self.decoded.get().is_some() {
            return None;
        }
        self.raw
            .as_deref()
            .map(|raw| (raw, self.len, self.max_entry_len))
    }

    /// The decoded half, materialising it from the retained RDB string on first use.
    ///
    /// The expects are sound HERE and only here: a `pending` hash is built only after
    /// `listpack::hash_listpack_shape` accepted the payload, which is the same
    /// acceptance `try_from_rdb` applies, and only `pending` leaves `raw` populated.
    fn decoded(&self) -> &VerbatimListpackHashDecoded {
        self.decoded.get_or_init(|| {
            let raw = self
                .raw
                .as_deref()
                .expect("a VerbatimListpackHash is either decoded or holds its rdb string");
            let (bytes, _) = fr_persist::rdb_decode_string_payload(raw)
                .expect("validated retained hash must decode its rdb string");
            let entries = fr_persist::listpack::decode_value_spans(&bytes)
                .expect("validated retained hash must decode its listpack");
            VerbatimListpackHashDecoded {
                bytes,
                entries,
                slots: std::cell::OnceCell::new(),
            }
        })
    }

    /// Pair count WITHOUT materialising. See the `len` field.
    #[must_use]
    pub fn len(&self) -> usize {
        self.len
    }

    #[must_use]
    pub fn get(&self, field: &[u8]) -> Option<&[u8]> {
        let d = self.decoded();
        let slots = d.slots();
        if slots.is_empty() {
            return None;
        }
        let mask = slots.len() - 1;
        let mut slot = (Self::field_hash(field) as usize) & mask;
        loop {
            let occupant = slots[slot];
            if occupant == 0 {
                return None;
            }
            let pair_index = occupant as usize - 1;
            if d.entries[pair_index * 2].as_bytes(&d.bytes) == field {
                return Some(d.entries[pair_index * 2 + 1].as_bytes(&d.bytes));
            }
            slot = (slot + 1) & mask;
        }
    }

    #[must_use]
    pub fn get_index(&self, index: usize) -> Option<(&[u8], &[u8])> {
        let d = self.decoded();
        let first = index.checked_mul(2)?;
        Some((
            d.entries.get(first)?.as_bytes(&d.bytes),
            d.entries.get(first + 1)?.as_bytes(&d.bytes),
        ))
    }

    #[must_use]
    pub fn iter(&self) -> VerbatimListpackHashIter<'_> {
        let d = self.decoded();
        VerbatimListpackHashIter {
            bytes: &d.bytes,
            entries: d.entries.as_chunks::<2>().0.iter(),
        }
    }
}

/// Borrowing iterator over a [`VerbatimListpackHash`] in RDB listpack order.
pub struct VerbatimListpackHashIter<'a> {
    bytes: &'a [u8],
    entries: std::slice::Iter<'a, [ListpackValueSpan; 2]>,
}

impl<'a> Iterator for VerbatimListpackHashIter<'a> {
    type Item = (&'a [u8], &'a [u8]);

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        let [field, value] = self.entries.next()?;
        Some((field.as_bytes(self.bytes), value.as_bytes(self.bytes)))
    }

    #[inline]
    fn size_hint(&self) -> (usize, Option<usize>) {
        self.entries.size_hint()
    }
}

impl<'a> ExactSizeIterator for VerbatimListpackHashIter<'a> {}

/// Storage for a hash's field→value map: a single-allocation mimalloc-aligned
/// [`PackedSlab`] while small (with fixed-stride zero-varint packing when all
/// fields share a length and all values share a length, falling back seamlessly
/// to varint-framed records), promoting to a [`CompactFieldMap`] hashtable past
/// the threshold, or retaining an immutable [`VerbatimListpackHash`] from RDB.
///
/// `size_of::<HashFieldMap>() == 16` (`Box<dyn HashStorage>`), so `Value::Hash`
/// stores it inline without an outer `Box`, keeping `size_of::<Value>() == 24`
/// and eliminating one heap allocation + 32 B per small hash key.
pub struct HashFieldMap(Box<dyn HashStorage>);

const _: () = assert!(
    std::mem::size_of::<HashFieldMap>() == 16,
    "HashFieldMap must be a 16-byte single-indirection handle so Value::Hash fits inline in 24 B"
);

enum HashView<'a> {
    Empty,
    Packed {
        header: PackedHeader,
        data: &'a [u8],
        payload_bytes: usize,
    },
    Hash(&'a CompactFieldMap),
    Listpack(&'a VerbatimListpackHash),
}

enum HashViewMut<'a> {
    Empty,
    PackedSlab {
        header: &'a mut PackedHeader,
        data: &'a mut [u8],
    },
    Fallback(&'a mut FallbackPacked),
    Hash(&'a mut CompactFieldMap),
    Listpack,
}

trait HashStorage: std::fmt::Debug + Send {
    fn view(&self) -> HashView<'_>;
    fn view_mut(&mut self) -> HashViewMut<'_>;
    fn clone_boxed(&self) -> Box<dyn HashStorage>;
    fn allocated_heap_bytes(&self) -> usize;
}

impl HashStorage for EmptySlab {
    #[inline]
    fn view(&self) -> HashView<'_> {
        HashView::Empty
    }
    #[inline]
    fn view_mut(&mut self) -> HashViewMut<'_> {
        HashViewMut::Empty
    }
    fn clone_boxed(&self) -> Box<dyn HashStorage> {
        Box::new(EmptySlab)
    }
    #[inline]
    fn allocated_heap_bytes(&self) -> usize {
        0
    }
}

impl<const N: usize> HashStorage for PackedSlab<N> {
    #[inline]
    fn view(&self) -> HashView<'_> {
        HashView::Packed {
            header: self.header,
            data: &self.data[..usize::from(self.header.byte_len)],
            payload_bytes: usize::from(self.header.aux),
        }
    }
    #[inline]
    fn view_mut(&mut self) -> HashViewMut<'_> {
        HashViewMut::PackedSlab {
            header: &mut self.header,
            data: &mut self.data,
        }
    }
    fn clone_boxed(&self) -> Box<dyn HashStorage> {
        Box::new(*self)
    }
    #[inline]
    fn allocated_heap_bytes(&self) -> usize {
        mimalloc_size_class(std::mem::size_of::<Self>())
    }
}

impl HashStorage for FallbackPacked {
    #[inline]
    fn view(&self) -> HashView<'_> {
        HashView::Packed {
            header: self.header,
            data: &self.data,
            payload_bytes: self.total_payload_bytes,
        }
    }
    #[inline]
    fn view_mut(&mut self) -> HashViewMut<'_> {
        HashViewMut::Fallback(self)
    }
    fn clone_boxed(&self) -> Box<dyn HashStorage> {
        Box::new(self.clone())
    }
    #[inline]
    fn allocated_heap_bytes(&self) -> usize {
        mimalloc_size_class(std::mem::size_of::<Self>())
            .saturating_add(mimalloc_size_class(self.data.capacity()))
    }
}

impl HashStorage for CompactFieldMap {
    #[inline]
    fn view(&self) -> HashView<'_> {
        HashView::Hash(self)
    }
    #[inline]
    fn view_mut(&mut self) -> HashViewMut<'_> {
        HashViewMut::Hash(self)
    }
    fn clone_boxed(&self) -> Box<dyn HashStorage> {
        Box::new(self.clone())
    }
    #[inline]
    fn allocated_heap_bytes(&self) -> usize {
        mimalloc_size_class(std::mem::size_of::<Self>()).saturating_add(self.inner_heap_bytes())
    }
}

impl HashStorage for VerbatimListpackHash {
    #[inline]
    fn view(&self) -> HashView<'_> {
        HashView::Listpack(self)
    }
    #[inline]
    fn view_mut(&mut self) -> HashViewMut<'_> {
        HashViewMut::Listpack
    }
    fn clone_boxed(&self) -> Box<dyn HashStorage> {
        Box::new(self.clone())
    }
    #[inline]
    fn allocated_heap_bytes(&self) -> usize {
        mimalloc_size_class(std::mem::size_of::<Self>()).saturating_add(self.inner_heap_bytes())
    }
}

define_packed_slab_allocator!(alloc_hash_packed_slab, HashStorage);

#[inline]
fn packed_hash_is_fixed(h: PackedHeader) -> bool {
    h.arg0 != PACKED_VARINT_MODE && h.arg1 != PACKED_VARINT_MODE
}

#[inline]
pub(crate) fn write_varint_into(dst: &mut [u8], mut pos: usize, mut n: usize) -> usize {
    if n < 0x80 {
        dst[pos] = n as u8;
        return pos + 1;
    }
    loop {
        let mut b = (n & 0x7f) as u8;
        n >>= 7;
        if n != 0 {
            b |= 0x80;
        }
        dst[pos] = b;
        pos += 1;
        if n == 0 {
            return pos;
        }
    }
}

fn packed_hash_locate(header: PackedHeader, data: &[u8], field: &[u8]) -> Option<Located> {
    if packed_hash_is_fixed(header) {
        let fk = usize::from(header.arg0);
        if field.len() != fk {
            return None;
        }
        let fv = usize::from(header.arg1);
        let stride = fk + fv;
        if stride == 0 {
            return if header.count > 0 {
                Some(Located {
                    record_start: 0,
                    value_enc_start: 0,
                    value_start: 0,
                    value_end: 0,
                })
            } else {
                None
            };
        }
        let mut pos = 0;
        for _ in 0..header.count {
            if data[pos..pos + fk] == *field {
                return Some(Located {
                    record_start: pos,
                    value_enc_start: pos + fk,
                    value_start: pos + fk,
                    value_end: pos + stride,
                });
            }
            pos += stride;
        }
        return None;
    }
    let mut pos = 0;
    while pos < data.len() {
        let record_start = pos;
        let (klen, k_start) = read_varint(data, pos);
        let k_end = k_start + klen;
        let (vlen, v_start) = read_varint(data, k_end);
        let v_end = v_start + vlen;
        if data[k_start..k_end] == *field {
            return Some(Located {
                record_start,
                value_enc_start: k_end,
                value_start: v_start,
                value_end: v_end,
            });
        }
        pos = v_end;
    }
    None
}

fn packed_hash_get_index(header: PackedHeader, data: &[u8], idx: usize) -> Option<(&[u8], &[u8])> {
    if idx >= usize::from(header.count) {
        return None;
    }
    if packed_hash_is_fixed(header) {
        let fk = usize::from(header.arg0);
        let fv = usize::from(header.arg1);
        let off = idx * (fk + fv);
        return Some((&data[off..off + fk], &data[off + fk..off + fk + fv]));
    }
    PackedStrMapIter {
        buf: data,
        pos: 0,
        remaining: usize::from(header.count),
        fixed_klen: PACKED_VARINT_MODE,
        fixed_vlen: PACKED_VARINT_MODE,
    }
    .nth(idx)
}

fn packed_hash_iter(header: PackedHeader, data: &[u8]) -> PackedStrMapIter<'_> {
    PackedStrMapIter {
        buf: data,
        pos: 0,
        remaining: usize::from(header.count),
        fixed_klen: header.arg0,
        fixed_vlen: header.arg1,
    }
}

fn packed_hash_to_varint_bytes(header: PackedHeader, data: &[u8]) -> Vec<u8> {
    if !packed_hash_is_fixed(header) {
        return data.to_vec();
    }
    let fk = usize::from(header.arg0);
    let fv = usize::from(header.arg1);
    let count = usize::from(header.count);
    let stride = fk + fv;
    let mut out = Vec::with_capacity(data.len() + count * 2);
    let mut pos = 0;
    for _ in 0..count {
        write_varint(&mut out, fk);
        out.extend_from_slice(&data[pos..pos + fk]);
        write_varint(&mut out, fv);
        out.extend_from_slice(&data[pos + fk..pos + stride]);
        pos += stride;
    }
    out
}

fn build_packed_hash_storage(pairs: &[(&[u8], &[u8])]) -> Box<dyn HashStorage> {
    if pairs.is_empty() {
        return Box::new(EmptySlab);
    }
    let first_k = pairs[0].0.len();
    let first_v = pairs[0].1.len();
    let mut all_fixed = first_k <= PACKED_MAX_VALUE && first_v <= PACKED_MAX_VALUE;
    let mut total_payload_bytes = 0_usize;
    let mut varint_bytes = 0_usize;
    for &(k, v) in pairs {
        if k.len() != first_k || v.len() != first_v {
            all_fixed = false;
        }
        total_payload_bytes = total_payload_bytes.saturating_add(k.len() + v.len());
        varint_bytes = varint_bytes
            .saturating_add(varint_len(k.len()) + k.len() + varint_len(v.len()) + v.len());
    }
    let count = u16::try_from(pairs.len()).unwrap_or(u16::MAX);
    if all_fixed && total_payload_bytes <= MAX_PACKED_SLAB_DATA {
        let header = PackedHeader {
            byte_len: total_payload_bytes as u16,
            count,
            arg0: first_k as u8,
            arg1: first_v as u8,
            aux: total_payload_bytes as u16,
        };
        return alloc_hash_packed_slab(total_payload_bytes, header, total_payload_bytes, |dst| {
            let mut pos = 0;
            for &(k, v) in pairs {
                dst[pos..pos + first_k].copy_from_slice(k);
                pos += first_k;
                dst[pos..pos + first_v].copy_from_slice(v);
                pos += first_v;
            }
        });
    }
    let header = PackedHeader {
        byte_len: u16::try_from(varint_bytes).unwrap_or(u16::MAX),
        count,
        arg0: PACKED_VARINT_MODE,
        arg1: PACKED_VARINT_MODE,
        aux: u16::try_from(total_payload_bytes).unwrap_or(u16::MAX),
    };
    alloc_hash_packed_slab(varint_bytes, header, total_payload_bytes, |dst| {
        let mut pos = 0;
        for &(k, v) in pairs {
            pos = write_varint_into(dst, pos, k.len());
            dst[pos..pos + k.len()].copy_from_slice(k);
            pos += k.len();
            pos = write_varint_into(dst, pos, v.len());
            dst[pos..pos + v.len()].copy_from_slice(v);
            pos += v.len();
        }
    })
}

impl Clone for HashFieldMap {
    fn clone(&self) -> Self {
        Self(self.0.clone_boxed())
    }
}

impl std::fmt::Debug for HashFieldMap {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.0.view() {
            HashView::Empty => f.write_str("HashFieldMap::Packed(empty)"),
            HashView::Packed { header, .. } => f
                .debug_struct("HashFieldMap::Packed")
                .field("len", &header.count)
                .field("byte_len", &header.byte_len)
                .field("fixed_klen", &header.arg0)
                .field("fixed_vlen", &header.arg1)
                .finish(),
            HashView::Hash(h) => f.debug_tuple("HashFieldMap::Hash").field(h).finish(),
            HashView::Listpack(l) => f.debug_tuple("HashFieldMap::Listpack").field(l).finish(),
        }
    }
}

impl Default for HashFieldMap {
    fn default() -> Self {
        Self(Box::new(EmptySlab))
    }
}

impl HashFieldMap {
    #[must_use]
    pub fn from_compact_hash(map: CompactFieldMap) -> Self {
        Self(Box::new(map))
    }

    #[must_use]
    #[inline]
    pub fn is_packed(&self) -> bool {
        matches!(self.0.view(), HashView::Empty | HashView::Packed { .. })
    }

    #[must_use]
    #[inline]
    pub fn is_hash(&self) -> bool {
        matches!(self.0.view(), HashView::Hash(_))
    }

    #[must_use]
    #[inline]
    pub fn is_listpack(&self) -> bool {
        matches!(self.0.view(), HashView::Listpack(_))
    }

    /// Exact mimalloc-rounded heap bytes owned by this hash map (excluding the
    /// 16-byte inline handle stored inside `Value::Hash`).
    #[must_use]
    #[inline]
    pub fn allocated_heap_bytes(&self) -> usize {
        self.0.allocated_heap_bytes()
    }

    /// Build the immutable RDB-load representation when the raw listpack remains
    /// within the current small-hash thresholds and has unique fields.
    pub fn try_from_rdb_listpack(
        bytes: Vec<u8>,
        max_entries: usize,
        max_value: usize,
    ) -> Result<Result<Self, Vec<u8>>, fr_persist::listpack::ListpackError> {
        VerbatimListpackHash::try_from_rdb(bytes, max_entries, max_value)
            .map(|map| map.map(|lp| Self(Box::new(lp))))
    }

    /// Retain an RDB-encoded hash listpack string UNDECODED, when its shape is one
    /// [`Self::try_from_rdb_listpack`] would have accepted.
    ///
    /// Returns the raw bytes back in `Err` for every shape that constructor declines
    /// -- an empty payload, a count over `max_entries`, an entry over `max_value` --
    /// so the caller keeps the established materialising route. The duplicate-field
    /// case is decided by the DECODER (`listpack::hash_listpack_shape`) and never
    /// reaches here.
    ///
    /// # Errors
    /// Never fails in the fallible sense; `Err` hands the untouched input back.
    pub fn pending_from_rdb_listpack(
        raw: Vec<u8>,
        pair_count: usize,
        max_entry_len: usize,
        max_entries: usize,
        max_value: usize,
    ) -> Result<Self, Vec<u8>> {
        if pair_count == 0 || pair_count > max_entries || max_entry_len > max_value {
            return Err(raw);
        }
        if VerbatimListpackHash::slot_capacity(pair_count).is_none()
            || u32::try_from(pair_count).is_err()
        {
            return Err(raw);
        }
        Ok(Self(Box::new(VerbatimListpackHash::pending(
            raw,
            pair_count,
            max_entry_len,
        ))))
    }

    /// The retained RDB string, when this hash was loaded from an RDB file and
    /// nothing has read it since. `None` for every other tier and every decoded one.
    #[must_use]
    pub fn retained_rdb_string(&self) -> Option<(&[u8], usize, usize)> {
        match self.0.view() {
            HashView::Listpack(l) => l.retained_rdb_string(),
            HashView::Empty | HashView::Packed { .. } | HashView::Hash(_) => None,
        }
    }

    /// For a packed hash, returns the exact sum of all field and value byte lengths in O(1) time.
    /// Returns `None` for hashtable and listpack representations.
    #[must_use]
    pub fn packed_total_bytes(&self) -> Option<usize> {
        match self.0.view() {
            HashView::Empty => Some(0),
            HashView::Packed { payload_bytes, .. } => Some(payload_bytes),
            HashView::Hash(_) | HashView::Listpack(_) => None,
        }
    }

    /// (frankenredis-qxfmr) Build a map from already-unique pairs in ONE O(n) pass.
    #[must_use]
    pub fn from_unique_pairs(pairs: Vec<(Vec<u8>, Vec<u8>)>) -> Self {
        let to_hash = pairs.len() > PACKED_MAX_ENTRIES
            || pairs
                .iter()
                .any(|(f, v)| f.len() > PACKED_MAX_VALUE || v.len() > PACKED_MAX_VALUE);
        if to_hash {
            let bytes: usize = pairs
                .iter()
                .map(|(f, v)| f.len() + v.len() + varint_len(f.len()) + varint_len(v.len()))
                .sum();
            let mut h = CompactFieldMap::with_capacity(pairs.len(), bytes);
            for (field, value) in pairs {
                h.insert(&field, &value);
            }
            Self(Box::new(h))
        } else {
            let mut stack = [(&[][..], &[][..]); PACKED_MAX_ENTRIES];
            for (slot, (f, v)) in stack.iter_mut().zip(pairs.iter()) {
                *slot = (f.as_slice(), v.as_slice());
            }
            Self(build_packed_hash_storage(&stack[..pairs.len()]))
        }
    }

    /// Specialized twin of [`Self::from_unique_pairs`] when caller has already tracked
    /// the maximum element length and total payload bytes during decode/ingestion.
    #[allow(dead_code)]
    #[must_use]
    pub fn from_unique_pairs_with_shape(
        pairs: Vec<(Vec<u8>, Vec<u8>)>,
        max_element_len: usize,
        total_payload_bytes: usize,
    ) -> Self {
        let to_hash = pairs.len() > PACKED_MAX_ENTRIES || max_element_len > PACKED_MAX_VALUE;
        if to_hash {
            let bytes = total_payload_bytes.saturating_add(
                pairs
                    .len()
                    .saturating_mul(varint_len(max_element_len).saturating_mul(2)),
            );
            let mut h = CompactFieldMap::with_capacity(pairs.len(), bytes);
            for (field, value) in pairs {
                h.insert(&field, &value);
            }
            Self(Box::new(h))
        } else {
            let mut stack = [(&[][..], &[][..]); PACKED_MAX_ENTRIES];
            for (slot, (f, v)) in stack.iter_mut().zip(pairs.iter()) {
                *slot = (f.as_slice(), v.as_slice());
            }
            Self(build_packed_hash_storage(&stack[..pairs.len()]))
        }
    }

    /// Borrowed-input specialized twin when caller has pre-tracked max element length and total payload bytes.
    #[must_use]
    pub fn from_unique_borrowed_pairs_with_shape<F: AsRef<[u8]>, V: AsRef<[u8]>>(
        pairs: &[(F, V)],
        max_element_len: usize,
        total_payload_bytes: usize,
    ) -> Self {
        Self::from_unique_pair_iter_with_shape(
            pairs.len(),
            max_element_len,
            total_payload_bytes,
            pairs.iter().map(|(f, v)| (f.as_ref(), v.as_ref())),
        )
    }

    #[must_use]
    pub fn from_unique_pair_iter_with_shape<'a>(
        pair_count: usize,
        max_element_len: usize,
        total_payload_bytes: usize,
        pairs: impl IntoIterator<Item = (&'a [u8], &'a [u8])>,
    ) -> Self {
        let to_hash = Self::tier_needs_hashtable(pair_count, max_element_len);
        if to_hash {
            let bytes = total_payload_bytes.saturating_add(
                pair_count.saturating_mul(varint_len(max_element_len).saturating_mul(2)),
            );
            let mut h = CompactFieldMap::with_capacity(pair_count, bytes);
            for (field, value) in pairs {
                h.append_known_absent(field, value);
            }
            Self(Box::new(h))
        } else {
            let mut stack = [(&[][..], &[][..]); PACKED_MAX_ENTRIES];
            let mut n = 0_usize;
            for pair in pairs {
                if n < PACKED_MAX_ENTRIES {
                    stack[n] = pair;
                }
                n += 1;
            }
            debug_assert!(n <= PACKED_MAX_ENTRIES);
            Self(build_packed_hash_storage(
                &stack[..n.min(PACKED_MAX_ENTRIES)],
            ))
        }
    }

    #[must_use]
    pub fn tier_needs_hashtable(pair_count: usize, max_element_len: usize) -> bool {
        pair_count > PACKED_MAX_ENTRIES || max_element_len > PACKED_MAX_VALUE
    }

    #[must_use]
    pub fn borrowed_pairs_need_hashtable(pairs: &[(&[u8], &[u8])]) -> bool {
        let max_element_len = pairs
            .iter()
            .map(|(f, v)| f.len().max(v.len()))
            .max()
            .unwrap_or(0);
        Self::tier_needs_hashtable(pairs.len(), max_element_len)
    }

    #[must_use]
    pub fn from_unique_pairs_borrowed(pairs: &[(&[u8], &[u8])]) -> Self {
        let mut max_element_len = 0_usize;
        let mut payload_bytes = 0_usize;
        for (f, v) in pairs {
            max_element_len = max_element_len.max(f.len()).max(v.len());
            payload_bytes += f.len() + v.len();
        }
        let to_hash = Self::tier_needs_hashtable(pairs.len(), max_element_len);
        if to_hash {
            let bytes = payload_bytes.saturating_add(
                pairs
                    .len()
                    .saturating_mul(varint_len(max_element_len).saturating_mul(2)),
            );
            let mut h = CompactFieldMap::with_capacity(pairs.len(), bytes);
            for (field, value) in pairs {
                h.append_known_absent(field, value);
            }
            Self(Box::new(h))
        } else {
            Self(build_packed_hash_storage(pairs))
        }
    }

    #[must_use]
    pub fn try_from_flat_pairs_hash_dedup(flat: &[&[u8]]) -> Option<(Self, usize)> {
        let npairs = flat.len() / 2;
        if npairs <= PACKED_MAX_ENTRIES {
            return None;
        }
        let bytes: usize = flat.iter().map(|s| s.len() + varint_len(s.len())).sum();
        let mut h = CompactFieldMap::with_capacity(npairs, bytes);
        let mut added = 0_usize;
        let (pairs, _) = flat.as_chunks::<2>();
        for p in pairs {
            if h.insert(p[0], p[1]).is_none() {
                added += 1;
            }
        }
        Some((Self(Box::new(h)), added))
    }

    #[must_use]
    pub fn try_update_existing_packed_borrowed(&mut self, flat: &[&[u8]]) -> Option<usize> {
        self.materialize_listpack();
        let pair_count = flat.len() / 2;
        let (header, data) = match self.0.view() {
            HashView::Packed { header, data, .. } => (header, data),
            HashView::Empty | HashView::Hash(_) | HashView::Listpack(_) => return None,
        };
        if header.count == 0 || pair_count < 8 {
            return None;
        }
        if packed_hash_iter(header, data)
            .any(|(field, value)| field.len() > PACKED_MAX_VALUE || value.len() > PACKED_MAX_VALUE)
            || flat
                .as_chunks::<2>()
                .0
                .iter()
                .any(|pair| pair[0].len() > PACKED_MAX_VALUE || pair[1].len() > PACKED_MAX_VALUE)
        {
            return None;
        }

        struct Pending<'a> {
            field: &'a [u8],
            value: &'a [u8],
            existed: bool,
        }

        let mut pending: Vec<Pending<'_>> = Vec::with_capacity(pair_count);
        let mut field_to_pending: std::collections::HashMap<
            &[u8],
            usize,
            foldhash::quality::RandomState,
        > = std::collections::HashMap::with_capacity_and_hasher(
            pair_count,
            foldhash::quality::RandomState::default(),
        );

        let (pairs, _) = flat.as_chunks::<2>();
        for pair in pairs {
            if let Some(&idx) = field_to_pending.get(pair[0]) {
                pending[idx].value = pair[1];
            } else {
                let idx = pending.len();
                field_to_pending.insert(pair[0], idx);
                pending.push(Pending {
                    field: pair[0],
                    value: pair[1],
                    existed: false,
                });
            }
        }

        let mut added = 0_usize;
        let rebuilt = {
            let mut pairs: Vec<(&[u8], &[u8])> =
                Vec::with_capacity(usize::from(header.count) + pending.len());
            for (field, value) in packed_hash_iter(header, data) {
                if let Some(&idx) = field_to_pending.get(field) {
                    pending[idx].existed = true;
                    pairs.push((field, pending[idx].value));
                } else {
                    pairs.push((field, value));
                }
            }
            for item in &pending {
                if !item.existed {
                    pairs.push((item.field, item.value));
                    added += 1;
                }
            }
            HashFieldMap::from_unique_pairs_borrowed(&pairs)
        };
        *self = rebuilt;
        Some(added)
    }

    #[must_use]
    pub fn len(&self) -> usize {
        match self.0.view() {
            HashView::Empty => 0,
            HashView::Packed { header, .. } => usize::from(header.count),
            HashView::Hash(h) => h.len(),
            HashView::Listpack(l) => l.len(),
        }
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    #[must_use]
    pub fn get(&self, field: &[u8]) -> Option<&[u8]> {
        match self.0.view() {
            HashView::Empty => None,
            HashView::Packed { header, data, .. } => {
                packed_hash_locate(header, data, field).map(|l| &data[l.value_start..l.value_end])
            }
            HashView::Hash(h) => h.get(field),
            HashView::Listpack(l) => l.get(field),
        }
    }

    #[must_use]
    pub fn contains_key(&self, field: &[u8]) -> bool {
        match self.0.view() {
            HashView::Empty => false,
            HashView::Packed { header, data, .. } => {
                packed_hash_locate(header, data, field).is_some()
            }
            HashView::Hash(h) => h.contains_key(field),
            HashView::Listpack(l) => l.get(field).is_some(),
        }
    }

    #[must_use]
    pub fn get_index(&self, idx: usize) -> Option<(&[u8], &[u8])> {
        match self.0.view() {
            HashView::Empty => None,
            HashView::Packed { header, data, .. } => packed_hash_get_index(header, data, idx),
            HashView::Hash(h) => h.get_index(idx),
            HashView::Listpack(l) => l.get_index(idx),
        }
    }

    fn materialize_listpack(&mut self) {
        let rebuilt = {
            let HashView::Listpack(listpack) = self.0.view() else {
                return;
            };
            let d = listpack.decoded();
            let pair_count = listpack.len;
            let max_element_len = listpack.max_entry_len;
            let total_payload_bytes: usize =
                d.entries.iter().map(ListpackValueSpan::byte_len).sum();
            HashFieldMap::from_unique_pair_iter_with_shape(
                pair_count,
                max_element_len,
                total_payload_bytes,
                d.entries
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|[field, value]| (field.as_bytes(&d.bytes), value.as_bytes(&d.bytes))),
            )
        };
        *self = rebuilt;
    }

    fn promote(&mut self) {
        let promoted = match self.0.view() {
            HashView::Empty => CompactFieldMap::new(),
            HashView::Packed { header, data, .. } => {
                let mut h = CompactFieldMap::new();
                for (k, v) in packed_hash_iter(header, data) {
                    h.insert(k, v);
                }
                h
            }
            HashView::Listpack(_) => {
                self.materialize_listpack();
                return;
            }
            HashView::Hash(_) => return,
        };
        self.0 = Box::new(promoted);
    }

    fn packed_upsert(
        &mut self,
        field: &[u8],
        value: &[u8],
        capture_old: bool,
    ) -> (bool, Option<Vec<u8>>) {
        // Fast path: empty slab -> single-entry fixed slab (or promote if oversized).
        if matches!(self.0.view(), HashView::Empty) {
            if field.len() > PACKED_MAX_VALUE || value.len() > PACKED_MAX_VALUE {
                let mut h = CompactFieldMap::new();
                h.append_known_absent(field, value);
                self.0 = Box::new(h);
                return (true, None);
            }
            self.0 = build_packed_hash_storage(&[(field, value)]);
            return (true, None);
        }

        // Check in-place mutation possibilities on PackedSlab / FallbackPacked.
        enum Action {
            Done(bool, Option<Vec<u8>>),
            PromoteAndInsert,
            ReallocFixedAppend,
            ReallocVarintUpdate {
                old_val: Option<Vec<u8>>,
                new_buf: Vec<u8>,
                new_count: u16,
                new_payload_bytes: usize,
            },
            ReallocVarintAppend {
                new_buf: Vec<u8>,
                new_count: u16,
                new_payload_bytes: usize,
            },
        }

        let action = match self.0.view_mut() {
            HashViewMut::PackedSlab { header, data } => {
                let active_len = usize::from(header.byte_len);
                if let Some(l) = packed_hash_locate(*header, &data[..active_len], field) {
                    let old_val = capture_old.then(|| data[l.value_start..l.value_end].to_vec());
                    let old_vlen = l.value_end - l.value_start;
                    let new_payload_bytes =
                        usize::from(header.aux).saturating_sub(old_vlen) + value.len();
                    if packed_hash_is_fixed(*header) {
                        if value.len() == usize::from(header.arg1) {
                            data[l.value_start..l.value_end].copy_from_slice(value);
                            Action::Done(false, old_val)
                        } else {
                            // Convert from fixed stride to varint and replace this field's value.
                            let mut varint = Vec::with_capacity(
                                active_len + usize::from(header.count) * 2 + value.len() + 2,
                            );
                            let fk = usize::from(header.arg0);
                            let fv = usize::from(header.arg1);
                            let stride = fk + fv;
                            let mut pos = 0;
                            let mut replaced = false;
                            for _ in 0..header.count {
                                let k = &data[pos..pos + fk];
                                let v = if !replaced && pos == l.record_start {
                                    replaced = true;
                                    value
                                } else {
                                    &data[pos + fk..pos + stride]
                                };
                                write_varint(&mut varint, k.len());
                                varint.extend_from_slice(k);
                                write_varint(&mut varint, v.len());
                                varint.extend_from_slice(v);
                                pos += stride;
                            }
                            Action::ReallocVarintUpdate {
                                old_val,
                                new_buf: varint,
                                new_count: header.count,
                                new_payload_bytes,
                            }
                        }
                    } else {
                        let (vlen_prefix, vlen_prefix_len) = encode_varint_array(value.len());
                        let new_enc_len = vlen_prefix_len + value.len();
                        let old_enc_len = l.value_end - l.value_enc_start;
                        let new_active = active_len - old_enc_len + new_enc_len;
                        if new_active <= data.len() && new_payload_bytes <= usize::from(u16::MAX) {
                            if new_enc_len > old_enc_len {
                                let grow = new_enc_len - old_enc_len;
                                data.copy_within(l.value_end..active_len, l.value_end + grow);
                            } else if new_enc_len < old_enc_len {
                                data.copy_within(
                                    l.value_end..active_len,
                                    l.value_enc_start + new_enc_len,
                                );
                            }
                            let vs = l.value_enc_start + vlen_prefix_len;
                            data[l.value_enc_start..vs]
                                .copy_from_slice(&vlen_prefix[..vlen_prefix_len]);
                            data[vs..l.value_enc_start + new_enc_len].copy_from_slice(value);
                            header.byte_len = new_active as u16;
                            header.aux = new_payload_bytes as u16;
                            Action::Done(false, old_val)
                        } else {
                            let mut new_buf = Vec::with_capacity(new_active);
                            new_buf.extend_from_slice(&data[..l.value_enc_start]);
                            new_buf.extend_from_slice(&vlen_prefix[..vlen_prefix_len]);
                            new_buf.extend_from_slice(value);
                            new_buf.extend_from_slice(&data[l.value_end..active_len]);
                            Action::ReallocVarintUpdate {
                                old_val,
                                new_buf,
                                new_count: header.count,
                                new_payload_bytes,
                            }
                        }
                    }
                } else {
                    // Absent field: check promotion threshold before appending.
                    if usize::from(header.count) >= PACKED_MAX_ENTRIES
                        || field.len() > PACKED_MAX_VALUE
                        || value.len() > PACKED_MAX_VALUE
                    {
                        Action::PromoteAndInsert
                    } else if packed_hash_is_fixed(*header)
                        && field.len() == usize::from(header.arg0)
                        && value.len() == usize::from(header.arg1)
                    {
                        let add = field.len() + value.len();
                        let new_active = active_len + add;
                        if new_active <= data.len() {
                            data[active_len..active_len + field.len()].copy_from_slice(field);
                            data[active_len + field.len()..new_active].copy_from_slice(value);
                            header.byte_len = new_active as u16;
                            header.count += 1;
                            header.aux += add as u16;
                            Action::Done(true, None)
                        } else {
                            Action::ReallocFixedAppend
                        }
                    } else if !packed_hash_is_fixed(*header) {
                        let (kp, kpl) = encode_varint_array(field.len());
                        let (vp, vpl) = encode_varint_array(value.len());
                        let rec_len = kpl + field.len() + vpl + value.len();
                        let new_active = active_len + rec_len;
                        let new_payload_bytes = usize::from(header.aux) + field.len() + value.len();
                        if new_active <= data.len() && new_payload_bytes <= usize::from(u16::MAX) {
                            let mut p = active_len;
                            data[p..p + kpl].copy_from_slice(&kp[..kpl]);
                            p += kpl;
                            data[p..p + field.len()].copy_from_slice(field);
                            p += field.len();
                            data[p..p + vpl].copy_from_slice(&vp[..vpl]);
                            p += vpl;
                            data[p..p + value.len()].copy_from_slice(value);
                            header.byte_len = new_active as u16;
                            header.count += 1;
                            header.aux = new_payload_bytes as u16;
                            Action::Done(true, None)
                        } else {
                            let mut new_buf = Vec::with_capacity(new_active);
                            new_buf.extend_from_slice(&data[..active_len]);
                            new_buf.extend_from_slice(&kp[..kpl]);
                            new_buf.extend_from_slice(field);
                            new_buf.extend_from_slice(&vp[..vpl]);
                            new_buf.extend_from_slice(value);
                            Action::ReallocVarintAppend {
                                new_buf,
                                new_count: header.count + 1,
                                new_payload_bytes,
                            }
                        }
                    } else {
                        // Currently fixed-stride, but new pair has different length -> convert to varint.
                        let mut new_buf = packed_hash_to_varint_bytes(*header, &data[..active_len]);
                        write_varint(&mut new_buf, field.len());
                        new_buf.extend_from_slice(field);
                        write_varint(&mut new_buf, value.len());
                        new_buf.extend_from_slice(value);
                        let new_payload_bytes = usize::from(header.aux) + field.len() + value.len();
                        Action::ReallocVarintAppend {
                            new_buf,
                            new_count: header.count + 1,
                            new_payload_bytes,
                        }
                    }
                }
            }
            HashViewMut::Fallback(fb) => {
                if let Some(l) = packed_hash_locate(fb.header, &fb.data, field) {
                    let old_val = capture_old.then(|| fb.data[l.value_start..l.value_end].to_vec());
                    let old_vlen = l.value_end - l.value_start;
                    fb.total_payload_bytes =
                        fb.total_payload_bytes.saturating_sub(old_vlen) + value.len();
                    let (vlen_prefix, vlen_prefix_len) = encode_varint_array(value.len());
                    let mut encoded = Vec::with_capacity(vlen_prefix_len + value.len());
                    encoded.extend_from_slice(&vlen_prefix[..vlen_prefix_len]);
                    encoded.extend_from_slice(value);
                    fb.data.splice(l.value_enc_start..l.value_end, encoded);
                    fb.header.byte_len = u16::try_from(fb.data.len()).unwrap_or(u16::MAX);
                    fb.header.aux = u16::try_from(fb.total_payload_bytes).unwrap_or(u16::MAX);
                    Action::Done(false, old_val)
                } else if usize::from(fb.header.count) >= PACKED_MAX_ENTRIES
                    || field.len() > PACKED_MAX_VALUE
                    || value.len() > PACKED_MAX_VALUE
                {
                    Action::PromoteAndInsert
                } else {
                    write_varint(&mut fb.data, field.len());
                    fb.data.extend_from_slice(field);
                    write_varint(&mut fb.data, value.len());
                    fb.data.extend_from_slice(value);
                    fb.header.count += 1;
                    fb.total_payload_bytes += field.len() + value.len();
                    fb.header.byte_len = u16::try_from(fb.data.len()).unwrap_or(u16::MAX);
                    fb.header.aux = u16::try_from(fb.total_payload_bytes).unwrap_or(u16::MAX);
                    Action::Done(true, None)
                }
            }
            HashViewMut::Empty | HashViewMut::Hash(_) | HashViewMut::Listpack => {
                unreachable!("packed_upsert called on non-packed storage")
            }
        };

        match action {
            Action::Done(added, old) => (added, old),
            Action::PromoteAndInsert => {
                self.promote();
                let HashViewMut::Hash(h) = self.0.view_mut() else {
                    unreachable!("promoted hash must be Hash variant");
                };
                if capture_old {
                    let old = h.insert(field, value);
                    (old.is_none(), old)
                } else {
                    (h.insert_borrowed(field, value), None)
                }
            }
            Action::ReallocFixedAppend => {
                let HashView::Packed { header, data, .. } = self.0.view() else {
                    unreachable!("fixed append expects packed view");
                };
                let new_len = data.len() + field.len() + value.len();
                let new_payload_bytes = usize::from(header.aux) + field.len() + value.len();
                let new_header = PackedHeader {
                    byte_len: u16::try_from(new_len).unwrap_or(u16::MAX),
                    count: header.count + 1,
                    arg0: header.arg0,
                    arg1: header.arg1,
                    aux: u16::try_from(new_payload_bytes).unwrap_or(u16::MAX),
                };
                let new_storage =
                    alloc_hash_packed_slab(new_len, new_header, new_payload_bytes, |dst| {
                        let base = data.len();
                        dst[..base].copy_from_slice(data);
                        dst[base..base + field.len()].copy_from_slice(field);
                        dst[base + field.len()..new_len].copy_from_slice(value);
                    });
                self.0 = new_storage;
                (true, None)
            }
            Action::ReallocVarintUpdate {
                old_val,
                new_buf,
                new_count,
                new_payload_bytes,
            } => {
                let new_header = PackedHeader {
                    byte_len: u16::try_from(new_buf.len()).unwrap_or(u16::MAX),
                    count: new_count,
                    arg0: PACKED_VARINT_MODE,
                    arg1: PACKED_VARINT_MODE,
                    aux: u16::try_from(new_payload_bytes).unwrap_or(u16::MAX),
                };
                self.0 =
                    alloc_hash_packed_slab(new_buf.len(), new_header, new_payload_bytes, |dst| {
                        dst.copy_from_slice(&new_buf);
                    });
                (false, old_val)
            }
            Action::ReallocVarintAppend {
                new_buf,
                new_count,
                new_payload_bytes,
            } => {
                let new_header = PackedHeader {
                    byte_len: u16::try_from(new_buf.len()).unwrap_or(u16::MAX),
                    count: new_count,
                    arg0: PACKED_VARINT_MODE,
                    arg1: PACKED_VARINT_MODE,
                    aux: u16::try_from(new_payload_bytes).unwrap_or(u16::MAX),
                };
                self.0 =
                    alloc_hash_packed_slab(new_buf.len(), new_header, new_payload_bytes, |dst| {
                        dst.copy_from_slice(&new_buf);
                    });
                (true, None)
            }
        }
    }

    /// Insert/overwrite, returning the previous value (matches `IndexMap::insert`).
    pub fn insert(&mut self, field: Vec<u8>, value: Vec<u8>) -> Option<Vec<u8>> {
        self.materialize_listpack();
        if let HashViewMut::Hash(h) = self.0.view_mut() {
            return h.insert(&field, &value);
        }
        self.packed_upsert(&field, &value, true).1
    }

    pub fn insert_borrowed(&mut self, field: &[u8], value: Vec<u8>) -> bool {
        self.insert_borrowed_slice(field, &value)
    }

    pub fn insert_borrowed_slice(&mut self, field: &[u8], value: &[u8]) -> bool {
        self.materialize_listpack();
        if let HashViewMut::Hash(h) = self.0.view_mut() {
            return h.insert_borrowed(field, value);
        }
        self.packed_upsert(field, value, false).0
    }

    /// Borrowed `HSETNX` primitive: inserts `(field, value)` iff `field` is absent,
    /// returning `true` when inserted and `false` when already present.
    pub fn insert_if_absent(&mut self, field: &[u8], value: &[u8]) -> bool {
        match self.0.view() {
            HashView::Listpack(l) => {
                if l.get(field).is_some() {
                    return false;
                }
                self.materialize_listpack();
                self.insert_borrowed_slice(field, value)
            }
            HashView::Empty => {
                self.packed_upsert(field, value, false);
                true
            }
            HashView::Packed { header, data, .. } => {
                if packed_hash_locate(header, data, field).is_some() {
                    return false;
                }
                self.packed_upsert(field, value, false);
                true
            }
            HashView::Hash(_) => {
                let HashViewMut::Hash(h) = self.0.view_mut() else {
                    unreachable!("hash view must match hash mut view");
                };
                h.insert_if_absent(field, value)
            }
        }
    }

    fn packed_remove(&mut self, field: &[u8], capture_old: bool) -> (bool, Option<Vec<u8>>) {
        let mut became_empty = false;
        let out = match self.0.view_mut() {
            HashViewMut::Empty => return (false, None),
            HashViewMut::PackedSlab { header, data } => {
                let active_len = usize::from(header.byte_len);
                let Some(l) = packed_hash_locate(*header, &data[..active_len], field) else {
                    return (false, None);
                };
                let old = capture_old.then(|| data[l.value_start..l.value_end].to_vec());
                let removed_payload = field.len() + (l.value_end - l.value_start);
                let rec_len = l.value_end - l.record_start;
                data.copy_within(l.value_end..active_len, l.record_start);
                header.byte_len = (active_len - rec_len) as u16;
                header.count -= 1;
                header.aux = header.aux.saturating_sub(removed_payload as u16);
                if header.count == 0 {
                    became_empty = true;
                }
                (true, old)
            }
            HashViewMut::Fallback(fb) => {
                let Some(l) = packed_hash_locate(fb.header, &fb.data, field) else {
                    return (false, None);
                };
                let old = capture_old.then(|| fb.data[l.value_start..l.value_end].to_vec());
                let removed_payload = field.len() + (l.value_end - l.value_start);
                fb.data.drain(l.record_start..l.value_end);
                fb.header.count -= 1;
                fb.total_payload_bytes = fb.total_payload_bytes.saturating_sub(removed_payload);
                fb.header.byte_len = u16::try_from(fb.data.len()).unwrap_or(u16::MAX);
                fb.header.aux = u16::try_from(fb.total_payload_bytes).unwrap_or(u16::MAX);
                if fb.header.count == 0 {
                    became_empty = true;
                }
                (true, old)
            }
            HashViewMut::Hash(_) | HashViewMut::Listpack => {
                unreachable!("packed_remove called on non-packed storage")
            }
        };
        if became_empty {
            self.0 = Box::new(EmptySlab);
        }
        out
    }

    pub fn shift_remove(&mut self, field: &[u8]) -> Option<Vec<u8>> {
        self.materialize_listpack();
        if let HashViewMut::Hash(h) = self.0.view_mut() {
            return h.shift_remove(field);
        }
        self.packed_remove(field, true).1
    }

    pub fn swap_remove(&mut self, field: &[u8]) -> Option<Vec<u8>> {
        self.materialize_listpack();
        if let HashViewMut::Hash(h) = self.0.view_mut() {
            return h.swap_remove(field);
        }
        self.packed_remove(field, true).1
    }

    pub fn delete(&mut self, field: &[u8]) -> bool {
        self.materialize_listpack();
        if let HashViewMut::Hash(h) = self.0.view_mut() {
            return h.delete(field);
        }
        self.packed_remove(field, false).0
    }

    #[must_use]
    pub fn iter(&self) -> HashFieldMapIter<'_> {
        match self.0.view() {
            HashView::Empty => HashFieldMapIter::Packed(PackedStrMapIter {
                buf: &[],
                pos: 0,
                remaining: 0,
                fixed_klen: PACKED_VARINT_MODE,
                fixed_vlen: PACKED_VARINT_MODE,
            }),
            HashView::Packed { header, data, .. } => {
                HashFieldMapIter::Packed(packed_hash_iter(header, data))
            }
            HashView::Hash(h) => HashFieldMapIter::Hash(h.iter()),
            HashView::Listpack(l) => HashFieldMapIter::Listpack(l.iter()),
        }
    }

    pub fn keys(&self) -> HashFieldMapKeyIter<'_> {
        match self.0.view() {
            HashView::Empty => HashFieldMapKeyIter::Packed(PackedStrMapIter {
                buf: &[],
                pos: 0,
                remaining: 0,
                fixed_klen: PACKED_VARINT_MODE,
                fixed_vlen: PACKED_VARINT_MODE,
            }),
            HashView::Packed { header, data, .. } => {
                HashFieldMapKeyIter::Packed(packed_hash_iter(header, data))
            }
            HashView::Hash(h) => HashFieldMapKeyIter::Hash(h.field_iter()),
            HashView::Listpack(l) => HashFieldMapKeyIter::Listpack(l.iter()),
        }
    }

    pub fn values(&self) -> impl Iterator<Item = &[u8]> {
        self.iter().map(|(_, v)| v)
    }
}

/// Map equality is order-independent on (field, value) pairs (matches
/// `IndexMap`'s `PartialEq`), so a Packed and a Hash map with the same entries
/// compare equal.
impl PartialEq for HashFieldMap {
    fn eq(&self, other: &Self) -> bool {
        self.len() == other.len() && self.iter().all(|(k, v)| other.get(k) == Some(v))
    }
}
impl Eq for HashFieldMap {}

impl FromIterator<(Vec<u8>, Vec<u8>)> for HashFieldMap {
    fn from_iter<I: IntoIterator<Item = (Vec<u8>, Vec<u8>)>>(iter: I) -> Self {
        let mut m = HashFieldMap::default();
        for (k, v) in iter {
            m.insert(k, v);
        }
        m
    }
}

/// (CrimsonHawk) Field-only iterator over a `HashFieldMap` (HKEYS / HSCAN
/// NOVALUES). The hashtable-range arm skips the per-entry value decode.
pub enum HashFieldMapKeyIter<'a> {
    Packed(PackedStrMapIter<'a>),
    Hash(CompactFieldMapFieldIter<'a>),
    Listpack(VerbatimListpackHashIter<'a>),
}

impl<'a> Iterator for HashFieldMapKeyIter<'a> {
    type Item = &'a [u8];
    fn next(&mut self) -> Option<Self::Item> {
        match self {
            HashFieldMapKeyIter::Packed(it) => it.next().map(|(k, _)| k),
            HashFieldMapKeyIter::Hash(it) => it.next(),
            HashFieldMapKeyIter::Listpack(it) => it.next().map(|(k, _)| k),
        }
    }

    #[inline]
    fn size_hint(&self) -> (usize, Option<usize>) {
        match self {
            HashFieldMapKeyIter::Packed(it) => it.size_hint(),
            HashFieldMapKeyIter::Hash(it) => it.size_hint(),
            HashFieldMapKeyIter::Listpack(it) => it.size_hint(),
        }
    }
}

impl<'a> ExactSizeIterator for HashFieldMapKeyIter<'a> {}

/// Borrowing iterator over a `HashFieldMap`'s (field, value) pairs.
pub enum HashFieldMapIter<'a> {
    Packed(PackedStrMapIter<'a>),
    Hash(CompactFieldMapIter<'a>),
    Listpack(VerbatimListpackHashIter<'a>),
}

impl<'a> Iterator for HashFieldMapIter<'a> {
    type Item = (&'a [u8], &'a [u8]);
    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        match self {
            HashFieldMapIter::Packed(it) => it.next(),
            HashFieldMapIter::Hash(it) => it.next(),
            HashFieldMapIter::Listpack(it) => it.next(),
        }
    }

    #[inline]
    fn size_hint(&self) -> (usize, Option<usize>) {
        match self {
            HashFieldMapIter::Packed(it) => it.size_hint(),
            HashFieldMapIter::Hash(it) => it.size_hint(),
            HashFieldMapIter::Listpack(it) => it.size_hint(),
        }
    }
}

impl<'a> ExactSizeIterator for HashFieldMapIter<'a> {}

// ─────────────── compact arena+index field map (frankenredis-ideww) ──────────

/// (frankenredis-ideww) Compact insertion-ordered field→value map for the
/// hashtable-range hash encoding (129+ fields). Stores every field+value pair
/// contiguously in ONE arena (no per-entry heap block, no per-entry stored u64
/// hash) with a small open-addressing index for O(1) lookup and an `order` list
/// for O(1) positional access + insertion-order iteration. Targets
/// ~redis-listpack RAM (~35-41 B/field vs the current `IndexMap` ~127) while
/// KEEPING O(1) get/insert — vs redis's listpack which is compact but O(n) scan.
/// Drop-in for the `IndexMap<HashFieldBytes,HashFieldBytes>` surface used by
/// `HashFieldMap::Hash`; NOT yet wired in (validated by an equivalence test vs
/// `IndexMap` first).
///
/// Entry layout in `buf`: `[flen varint][field][vlen varint][value]`. A value
/// update appends a fresh entry (old bytes become dead, reclaimed by `compact`
/// once dead exceeds half the arena) and keeps the field's order position, so
/// HGETALL/HKEYS/HVALS order is byte-for-byte identical to `IndexMap::insert`.
#[derive(Clone, Debug, Default)]
#[allow(dead_code)] // wired into HashFieldMap::Hash in a follow-up (frankenredis-ideww)
pub struct CompactFieldMap {
    buf: Vec<u8>,
    /// `buf` offsets of live entries, in insertion order. `order.len()` == count.
    order: Vec<u32>,
    /// (frankenredis-ym6ih) Back-pointer: `slot_of[pos]` is the `slots` index
    /// that points at order position `pos` (so `slots[slot_of[pos]] == pos + 2`).
    /// Lets `swap_remove` repoint a moved entry's slot in O(1) without re-probing
    /// by its field bytes (killing a probe + an owned-field allocation per
    /// delete). `slot_of.len()` == `order.len()`; rebuilt by `rehash`.
    slot_of: Vec<u32>,
    /// Open-addressing slots (linear probe). 0 = EMPTY, 1 = TOMBSTONE, else the
    /// occupant's `pos_in_order + 2`. `slots.len()` is a power of two (or 0).
    slots: Vec<u32>,
    /// (CrimsonHawk) Per-slot 1-byte hash tag (top byte of the field hash),
    /// parallel to `slots` (`tags.len() == slots.len()`). Probing compares the
    /// tag before touching the arena, so a tag mismatch skips the
    /// `order`→arena decode + `memcmp` entirely — the SwissTable h2 trick. This
    /// closes the per-probe arena-indirection cost vs redis's pointer-in-dict
    /// entries on membership-heavy ops (SINTER/SDIFF/`contains`). A slot always
    /// holds the same field until tombed (swap_remove repoints keep the field),
    /// and TOMB/EMPTY are checked via `slots` before the tag, so tags only need
    /// writing where a slot becomes occupied (insert + rehash); deletes leave a
    /// stale-but-ignored tag. Tag collisions are harmless — the `memcmp` still
    /// confirms. Stored bytes are transient (never serialised).
    tags: Vec<u8>,
    /// Dead (unreferenced) bytes in `buf`, from value updates / removals.
    dead: usize,
    /// Tombstone slot count (for the rehash-on-load trigger).
    tombs: usize,
    state: foldhash::quality::RandomState,
}

impl CompactFieldMap {
    #[must_use]
    pub fn inner_heap_bytes(&self) -> usize {
        mimalloc_size_class(self.buf.capacity())
            .saturating_add(mimalloc_size_class(
                self.order
                    .capacity()
                    .saturating_mul(std::mem::size_of::<u32>()),
            ))
            .saturating_add(mimalloc_size_class(
                self.slot_of
                    .capacity()
                    .saturating_mul(std::mem::size_of::<u32>()),
            ))
            .saturating_add(mimalloc_size_class(
                self.slots
                    .capacity()
                    .saturating_mul(std::mem::size_of::<u32>()),
            ))
            .saturating_add(mimalloc_size_class(self.tags.capacity()))
    }
}

#[allow(dead_code)]
const CFM_EMPTY: u32 = 0;
#[allow(dead_code)]
const CFM_TOMB: u32 = 1;

#[allow(dead_code)]
#[inline]
fn cfm_decode(buf: &[u8], off: u32) -> (std::ops::Range<usize>, std::ops::Range<usize>) {
    let off = off as usize;
    let (flen, p) = read_varint(buf, off);
    let (fs, fe) = (p, p + flen);
    let (vlen, p2) = read_varint(buf, fe);
    let (vs, ve) = (p2, p2 + vlen);
    (fs..fe, vs..ve)
}

/// (CrimsonHawk) Decode ONLY the field byte-range of an entry, skipping the
/// value-length varint that `cfm_decode` also reads. Membership probing
/// (`lookup_slot`) compares only the field, so reading the value varint per
/// probe is wasted — and for the set encoding (members carry an empty value)
/// it is pure overhead on the SINTER/SDIFF/`contains` hot loops. Byte-identical
/// field range to `cfm_decode(..).0`.
#[inline]
fn cfm_field_range(buf: &[u8], off: u32) -> std::ops::Range<usize> {
    let off = off as usize;
    let (flen, p) = read_varint(buf, off);
    p..p + flen
}

/// Inline short-slice byte equality avoiding libc `memcmp` PLT calls for the
/// dominant 1..=16-byte hash-field / set-member keys (e.g. `m12`, `field:42`).
/// Fixed-width overlapping head+tail loads lower to two register compares with
/// zero PLT overhead, staying 100% safe Rust.
#[inline(always)]
fn bytes_eq_short_inline(a: &[u8], b: &[u8]) -> bool {
    let len = a.len();
    if len != b.len() {
        return false;
    }
    match len {
        0 => true,
        1 => a[0] == b[0],
        2 => u16::from_ne_bytes([a[0], a[1]]) == u16::from_ne_bytes([b[0], b[1]]),
        3 => u16::from_ne_bytes([a[0], a[1]]) == u16::from_ne_bytes([b[0], b[1]]) && a[2] == b[2],
        4..=8 => {
            let a0 = u32::from_ne_bytes([a[0], a[1], a[2], a[3]]);
            let b0 = u32::from_ne_bytes([b[0], b[1], b[2], b[3]]);
            let tail = len - 4;
            let a1 = u32::from_ne_bytes([a[tail], a[tail + 1], a[tail + 2], a[tail + 3]]);
            let b1 = u32::from_ne_bytes([b[tail], b[tail + 1], b[tail + 2], b[tail + 3]]);
            a0 == b0 && a1 == b1
        }
        9..=16 => {
            let a0 = u64::from_ne_bytes([a[0], a[1], a[2], a[3], a[4], a[5], a[6], a[7]]);
            let b0 = u64::from_ne_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]);
            let tail = len - 8;
            let a1 = u64::from_ne_bytes([
                a[tail],
                a[tail + 1],
                a[tail + 2],
                a[tail + 3],
                a[tail + 4],
                a[tail + 5],
                a[tail + 6],
                a[tail + 7],
            ]);
            let b1 = u64::from_ne_bytes([
                b[tail],
                b[tail + 1],
                b[tail + 2],
                b[tail + 3],
                b[tail + 4],
                b[tail + 5],
                b[tail + 6],
                b[tail + 7],
            ]);
            a0 == b0 && a1 == b1
        }
        _ => a == b,
    }
}

#[allow(dead_code)]
impl CompactFieldMap {
    #[must_use]
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// (frankenredis-cfm-presize) Build an empty map already sized for `entries`
    /// inserts and ~`buf_bytes` of arena payload. Pre-sizing `slots` to a
    /// power-of-two big enough that the load factor stays < 0.75 across all
    /// `entries` inserts means the per-insert grow check never fires `rehash`,
    /// and reserving `buf`/`order`/`slot_of` removes the incremental reallocs.
    /// Byte-identical to `new()` + the same insert sequence (`insert` maintains
    /// `slot_of` incrementally; the only thing skipped is intermediate rehashing
    /// and buffer growth). Used by the unique-pairs bulk builders (RDB / DEBUG
    /// RELOAD load of a hashtable-encoded hash).
    #[must_use]
    pub(crate) fn with_capacity(entries: usize, buf_bytes: usize) -> Self {
        let mut m = Self::default();
        if entries > 0 {
            m.buf.reserve(buf_bytes);
            m.order.reserve(entries);
            m.slot_of.reserve(entries);
            let cap = ((entries + 1) * 2).next_power_of_two().max(8);
            m.slots = vec![CFM_EMPTY; cap];
            m.tags = vec![0u8; cap];
        }
        m
    }

    #[must_use]
    pub(crate) fn len(&self) -> usize {
        self.order.len()
    }

    #[must_use]
    pub(crate) fn is_empty(&self) -> bool {
        self.order.is_empty()
    }

    fn hash(&self, field: &[u8]) -> u64 {
        use std::hash::BuildHasher;
        self.state.hash_one(field)
    }

    fn entry_size(&self, off: u32) -> usize {
        let (_, vr) = cfm_decode(&self.buf, off);
        vr.end - off as usize
    }

    /// Returns the `order` position of `field`, or `None`.
    #[inline]
    fn lookup(&self, field: &[u8]) -> Option<usize> {
        self.lookup_slot(field).map(|(pos, _)| pos)
    }

    /// Returns `(order_position, slot_index)` for `field`, or `None`. The slot
    /// index lets removers tombstone/repoint the slot directly instead of
    /// re-probing by field bytes (frankenredis-ym6ih).
    fn lookup_slot(&self, field: &[u8]) -> Option<(usize, usize)> {
        self.lookup_slot_prehashed(field, self.hash(field))
    }

    /// (CrimsonHawk) `lookup_slot` with a precomputed hash, so an insert can hash
    /// the field ONCE and reuse it for both the existence probe and the empty-slot
    /// placement (the new-field path re-hashed the same bytes a second time). `h`
    /// MUST equal `self.hash(field)`; byte-identical to `lookup_slot`.
    fn lookup_slot_prehashed(&self, field: &[u8], h: u64) -> Option<(usize, usize)> {
        if self.slots.is_empty() {
            return None;
        }
        let mask = self.slots.len() - 1;
        let tag = (h >> 56) as u8;
        let mut slot = (h as usize) & mask;
        loop {
            let s = self.slots[slot];
            if s == CFM_EMPTY {
                return None;
            }
            // Compare the 1-byte hash tag before the arena decode + byte compare; a
            // mismatch (the common case for a colliding-slot probe) skips both.
            if s != CFM_TOMB && self.tags[slot] == tag {
                let pos = (s - 2) as usize;
                let fr = cfm_field_range(&self.buf, self.order[pos]);
                if bytes_eq_short_inline(&self.buf[fr], field) {
                    return Some((pos, slot));
                }
            }
            slot = (slot + 1) & mask;
        }
    }

    /// Batch membership check hoisting the slot/tag/order/arena slices and mask
    /// once across all `members`, using inline short-key equality to avoid libc
    /// `memcmp` PLT overhead. Byte-identical to calling `contains_key` per member.
    #[inline]
    pub(crate) fn for_each_contains<M: AsRef<[u8]>>(&self, members: &[M], mut f: impl FnMut(bool)) {
        if self.slots.is_empty() {
            for _ in members {
                f(false);
            }
            return;
        }
        let slots = self.slots.as_slice();
        let tags = self.tags.as_slice();
        let order = self.order.as_slice();
        let buf = self.buf.as_slice();
        let mask = slots.len() - 1;
        for m in members {
            let field = m.as_ref();
            let h = self.hash(field);
            let tag = (h >> 56) as u8;
            let mut slot = (h as usize) & mask;
            let found = loop {
                let s = slots[slot];
                if s == CFM_EMPTY {
                    break false;
                }
                if s != CFM_TOMB && tags[slot] == tag {
                    let pos = (s - 2) as usize;
                    let fr = cfm_field_range(buf, order[pos]);
                    if bytes_eq_short_inline(&buf[fr], field) {
                        break true;
                    }
                }
                slot = (slot + 1) & mask;
            };
            f(found);
        }
    }

    /// Rebuild `slots` at `new_cap` (power of two), dropping tombstones and
    /// re-probing every live entry from `order`.
    fn rehash(&mut self, new_cap: usize) {
        let cap = new_cap.next_power_of_two().max(8);
        let mut slots = vec![CFM_EMPTY; cap];
        let mut tags = vec![0u8; cap];
        let mut slot_of = vec![0u32; self.order.len()];
        let mask = cap - 1;
        for (pos, &off) in self.order.iter().enumerate() {
            let fr = cfm_field_range(&self.buf, off);
            // Re-hash from the field bytes already in `buf`.
            let h = {
                use std::hash::BuildHasher;
                self.state.hash_one(&self.buf[fr])
            };
            let mut slot = (h as usize) & mask;
            while slots[slot] != CFM_EMPTY {
                slot = (slot + 1) & mask;
            }
            slots[slot] = (pos as u32) + 2;
            tags[slot] = (h >> 56) as u8;
            slot_of[pos] = slot as u32;
        }
        self.slots = slots;
        self.tags = tags;
        self.slot_of = slot_of;
        self.tombs = 0;
    }

    /// Rebuild the slot table at the smallest power-of-two that fits the live entries and release
    /// unused `buf`/`order`/`slot_of` capacity. `rehash` rebuilds from `order`, so insertion order
    /// — hence iteration order and every reply — is byte-identical. Skips the rehash when the slot
    /// table is already minimal, so it is ~free on a tightly-built map. (cc_fr set-algebra presize)
    pub(crate) fn shrink_to_fit(&mut self) {
        let target = (((self.order.len() + 1) * 2).next_power_of_two()).max(8);
        if target < self.slots.len() {
            self.rehash(target);
        }
        self.buf.shrink_to_fit();
        self.order.shrink_to_fit();
        self.slot_of.shrink_to_fit();
    }

    fn append_entry(&mut self, field: &[u8], value: &[u8]) -> u32 {
        let off = self.buf.len() as u32;
        write_varint(&mut self.buf, field.len());
        self.buf.extend_from_slice(field);
        write_varint(&mut self.buf, value.len());
        self.buf.extend_from_slice(value);
        off
    }

    /// Insert a field the caller has ALREADY proven absent, skipping the
    /// existence probe.
    ///
    /// `insert` hashes, then walks `lookup_slot_prehashed` comparing tags and
    /// full field bytes, before discovering what a bulk builder already knows:
    /// the field is new. On a 160-field hash RESTORE that probe measured 8,718
    /// instructions per op, against a caller that had just proven uniqueness
    /// with its own pass. Placement still hashes and still probes for a free
    /// slot — only the "is it already here?" walk disappears, so the resulting
    /// map is identical to `insert`'s for unique input.
    ///
    /// CONTRACT: `field` must not already be present. Violating it stores a
    /// duplicate rather than overwriting, which is why this is `pub(crate)` and
    /// used only from the `from_unique_*` builders.
    /// (frankenredis-33832)
    pub(crate) fn append_known_absent(&mut self, field: &[u8], value: &[u8]) {
        let h = self.hash(field);
        // New field. Ensure load factor < 0.75 (count slots used incl tombstones).
        let used = self.order.len() + self.tombs + 1;
        if self.slots.is_empty() || used * 4 >= self.slots.len() * 3 {
            let target = (self.order.len() + 1) * 2;
            self.rehash(target.max(self.slots.len()));
        }
        let new_off = self.append_entry(field, value);
        let pos = self.order.len();
        self.order.push(new_off);
        let mask = self.slots.len() - 1;
        let tag = (h >> 56) as u8;
        let mut slot = (h as usize) & mask;
        let mut first_tomb: Option<usize> = None;
        loop {
            let s = self.slots[slot];
            if s == CFM_EMPTY {
                let target = first_tomb.unwrap_or(slot);
                if self.slots[target] == CFM_TOMB {
                    self.tombs -= 1;
                }
                self.slots[target] = (pos as u32) + 2;
                self.tags[target] = tag;
                self.slot_of.push(target as u32);
                break;
            }
            if s == CFM_TOMB && first_tomb.is_none() {
                first_tomb = Some(slot);
            }
            slot = (slot + 1) & mask;
        }
        // No `maybe_compact` here: a fresh build never marks an entry dead, so
        // the compaction test can only ever be false. `insert` has to keep it
        // because it reaches this path after an overwrite.
    }

    /// Insert `field`→`value`; returns the previous value if the field existed.
    /// Matches `IndexMap::insert` (existing field keeps its position).
    pub(crate) fn insert(&mut self, field: &[u8], value: &[u8]) -> Option<Vec<u8>> {
        // (CrimsonHawk) Hash the field ONCE and reuse it for the existence probe and
        // (on the new-field path) the empty-slot placement — the placement re-hashed the
        // same bytes. `h` is stable across the rehash below (it hashes field bytes, not
        // slot layout), so reuse is byte-identical.
        let h = self.hash(field);
        if let Some((pos, _)) = self.lookup_slot_prehashed(field, h) {
            let old_off = self.order[pos];
            let (_, vr) = cfm_decode(&self.buf, old_off);
            let old_value = self.buf[vr.clone()].to_vec();
            if value.len() == vr.len() {
                self.buf[vr].copy_from_slice(value);
                return Some(old_value);
            }
            self.dead += self.entry_size(old_off);
            let new_off = self.append_entry(field, value);
            self.order[pos] = new_off;
            self.maybe_compact();
            return Some(old_value);
        }
        // New field. Ensure load factor < 0.75 (count slots used incl tombstones).
        let used = self.order.len() + self.tombs + 1;
        if self.slots.is_empty() || used * 4 >= self.slots.len() * 3 {
            let target = (self.order.len() + 1) * 2;
            self.rehash(target.max(self.slots.len()));
        }
        let new_off = self.append_entry(field, value);
        let pos = self.order.len();
        self.order.push(new_off);
        // Probe for an EMPTY or reusable TOMBSTONE slot (reuse the hash from above).
        let mask = self.slots.len() - 1;
        let tag = (h >> 56) as u8;
        let mut slot = (h as usize) & mask;
        let mut first_tomb: Option<usize> = None;
        loop {
            let s = self.slots[slot];
            if s == CFM_EMPTY {
                let target = first_tomb.unwrap_or(slot);
                if self.slots[target] == CFM_TOMB {
                    self.tombs -= 1;
                }
                self.slots[target] = (pos as u32) + 2;
                self.tags[target] = tag;
                self.slot_of.push(target as u32);
                break;
            }
            if s == CFM_TOMB && first_tomb.is_none() {
                first_tomb = Some(slot);
            }
            slot = (slot + 1) & mask;
        }
        self.maybe_compact();
        None
    }

    /// Borrowed-field upsert for callers that only need to know whether the
    /// field was new. Existing-field updates avoid allocating the old value; if
    /// the replacement value has the same byte length, the arena entry is
    /// rewritten in place instead of appending a dead record.
    pub(crate) fn insert_borrowed(&mut self, field: &[u8], value: &[u8]) -> bool {
        // (CrimsonHawk) Hash once; reuse for the probe and the new-field placement.
        let h = self.hash(field);
        if let Some((pos, _)) = self.lookup_slot_prehashed(field, h) {
            let old_off = self.order[pos];
            let (_, vr) = cfm_decode(&self.buf, old_off);
            if value.len() == vr.len() {
                self.buf[vr].copy_from_slice(value);
            } else {
                self.dead += self.entry_size(old_off);
                let new_off = self.append_entry(field, value);
                self.order[pos] = new_off;
                self.maybe_compact();
            }
            return false;
        }

        // New field. Ensure load factor < 0.75 (count slots used incl tombstones).
        let used = self.order.len() + self.tombs + 1;
        if self.slots.is_empty() || used * 4 >= self.slots.len() * 3 {
            let target = (self.order.len() + 1) * 2;
            self.rehash(target.max(self.slots.len()));
        }
        let new_off = self.append_entry(field, value);
        let pos = self.order.len();
        self.order.push(new_off);
        let mask = self.slots.len() - 1;
        let tag = (h >> 56) as u8;
        let mut slot = (h as usize) & mask;
        let mut first_tomb: Option<usize> = None;
        loop {
            let s = self.slots[slot];
            if s == CFM_EMPTY {
                let target = first_tomb.unwrap_or(slot);
                if self.slots[target] == CFM_TOMB {
                    self.tombs -= 1;
                }
                self.slots[target] = (pos as u32) + 2;
                self.tags[target] = tag;
                self.slot_of.push(target as u32);
                break;
            }
            if s == CFM_TOMB && first_tomb.is_none() {
                first_tomb = Some(slot);
            }
            slot = (slot + 1) & mask;
        }
        self.maybe_compact();
        true
    }

    /// Borrowed `HSETNX` primitive for [`CompactFieldMap`]: hashes `field` once,
    /// returns `false` if already present, and otherwise appends and indexes the
    /// new entry using the same precomputed hash.
    pub(crate) fn insert_if_absent(&mut self, field: &[u8], value: &[u8]) -> bool {
        let h = self.hash(field);
        if self.lookup_slot_prehashed(field, h).is_some() {
            return false;
        }
        let used = self.order.len() + self.tombs + 1;
        if self.slots.is_empty() || used * 4 >= self.slots.len() * 3 {
            let target = (self.order.len() + 1) * 2;
            self.rehash(target.max(self.slots.len()));
        }
        let new_off = self.append_entry(field, value);
        let pos = self.order.len();
        self.order.push(new_off);
        let mask = self.slots.len() - 1;
        let tag = (h >> 56) as u8;
        let mut slot = (h as usize) & mask;
        let mut first_tomb: Option<usize> = None;
        loop {
            let s = self.slots[slot];
            if s == CFM_EMPTY {
                let target = first_tomb.unwrap_or(slot);
                if self.slots[target] == CFM_TOMB {
                    self.tombs -= 1;
                }
                self.slots[target] = (pos as u32) + 2;
                self.tags[target] = tag;
                self.slot_of.push(target as u32);
                break;
            }
            if s == CFM_TOMB && first_tomb.is_none() {
                first_tomb = Some(slot);
            }
            slot = (slot + 1) & mask;
        }
        self.maybe_compact();
        true
    }

    #[must_use]
    pub(crate) fn get(&self, field: &[u8]) -> Option<&[u8]> {
        let pos = self.lookup(field)?;
        let (_, vr) = cfm_decode(&self.buf, self.order[pos]);
        Some(&self.buf[vr])
    }

    #[must_use]
    #[inline]
    pub(crate) fn contains_key(&self, field: &[u8]) -> bool {
        self.lookup(field).is_some()
    }

    /// The (field, value) at insertion-order index `idx`.
    #[must_use]
    #[inline]
    pub(crate) fn get_index(&self, idx: usize) -> Option<(&[u8], &[u8])> {
        let off = *self.order.get(idx)?;
        let (fr, vr) = cfm_decode(&self.buf, off);
        Some((&self.buf[fr], &self.buf[vr]))
    }

    /// (CrimsonHawk) Field bytes at order position `idx`, skipping the value
    /// decode. For the set encoding (members carry an empty value) the value
    /// range is always discarded by callers, so reading its varint per element
    /// is pure overhead on set iteration (SMEMBERS/SPOP/SUNION/SINTER base-walk).
    #[must_use]
    pub(crate) fn field_at(&self, idx: usize) -> Option<&[u8]> {
        let off = *self.order.get(idx)?;
        Some(&self.buf[cfm_field_range(&self.buf, off)])
    }

    #[must_use]
    pub(crate) fn iter(&self) -> CompactFieldMapIter<'_> {
        CompactFieldMapIter { map: self, pos: 0 }
    }

    /// (CrimsonHawk) Field-only iterator (skips the value decode per entry) for
    /// keys-only consumers like HKEYS / HSCAN NOVALUES on a hashtable-range hash.
    #[must_use]
    pub(crate) fn field_iter(&self) -> CompactFieldMapFieldIter<'_> {
        CompactFieldMapFieldIter { map: self, pos: 0 }
    }

    /// (frankenredis-ym6ih) Swap-remove the live entry at order position `pos`,
    /// whose index slot is `slot`. O(1) and probe-free: tombstone `slot`, move
    /// the last entry into the gap, and repoint *its* slot via the `slot_of`
    /// back-pointer (no re-probe, no owned-field allocation). Callers reclaim the
    /// dead arena bytes (`self.dead += entry_size`) and read any return value
    /// before calling. Order is NOT preserved.
    fn remove_at(&mut self, pos: usize, slot: usize) {
        self.slots[slot] = CFM_TOMB;
        self.tombs += 1;
        let last = self.order.len() - 1;
        if pos != last {
            self.order[pos] = self.order[last];
            let moved_slot = self.slot_of[last] as usize;
            self.slots[moved_slot] = (pos as u32) + 2;
            self.slot_of[pos] = moved_slot as u32;
        }
        self.order.pop();
        self.slot_of.pop();
        self.maybe_compact();
    }

    /// Order-preserving remove (HDEL on small/listpack-range hashes). O(n).
    pub(crate) fn shift_remove(&mut self, field: &[u8]) -> Option<Vec<u8>> {
        let pos = self.lookup(field)?;
        let off = self.order[pos];
        let (_, vr) = cfm_decode(&self.buf, off);
        let value = self.buf[vr].to_vec();
        self.dead += self.entry_size(off);
        self.order.remove(pos);
        // Positions shifted → rebuild the index from `order`.
        self.rehash(self.slots.len().max(8));
        self.maybe_compact();
        Some(value)
    }

    /// Unordered remove (HDEL on hashtable-range hashes, where order is
    /// unspecified). O(1): swap the last entry into the gap. Returns the removed
    /// value; use [`delete`](Self::delete) when the value is discarded.
    pub(crate) fn swap_remove(&mut self, field: &[u8]) -> Option<Vec<u8>> {
        let (pos, slot) = self.lookup_slot(field)?;
        let off = self.order[pos];
        let (_, vr) = cfm_decode(&self.buf, off);
        let value = self.buf[vr].to_vec();
        self.dead += self.entry_size(off);
        self.remove_at(pos, slot);
        Some(value)
    }

    /// (frankenredis-ym6ih) Unordered remove that does NOT allocate the removed
    /// value — for HDEL/SREM, which only need a removed/not-found flag. Otherwise
    /// identical to [`swap_remove`](Self::swap_remove). One probe + zero owned
    /// allocations per delete (vs the prior 3 probes + 2 allocs).
    pub(crate) fn delete(&mut self, field: &[u8]) -> bool {
        let Some((pos, slot)) = self.lookup_slot(field) else {
            return false;
        };
        self.dead += self.entry_size(self.order[pos]);
        self.remove_at(pos, slot);
        true
    }

    /// Swap-remove the entry at insertion-order position `idx`, returning its
    /// (field, value). O(1), order NOT preserved (matches `IndexMap::swap_remove_index`).
    pub(crate) fn remove_index(&mut self, idx: usize) -> Option<(Vec<u8>, Vec<u8>)> {
        if idx >= self.order.len() {
            return None;
        }
        let off = self.order[idx];
        let (fr, vr) = cfm_decode(&self.buf, off);
        let field = self.buf[fr].to_vec();
        let value = self.buf[vr].to_vec();
        self.dead += self.entry_size(off);
        let slot = self.slot_of[idx] as usize;
        self.remove_at(idx, slot);
        Some((field, value))
    }

    /// Reclaim dead arena bytes and/or shrink-rebuild the index when either has
    /// grown past half. Offsets change, so `order` + `slots` are rebuilt.
    // (frankenredis-33832) Called once per insert, and its whole body is two
    // comparisons that are false for every build that never deletes — but it was
    // out of line, so each insert paid a call. Measured at 4,800 instructions per
    // op on a 160-field hash RESTORE.
    #[inline]
    fn maybe_compact(&mut self) {
        if self.dead * 2 > self.buf.len() && self.dead > 64 {
            let mut new_buf = Vec::with_capacity(self.buf.len() - self.dead);
            let mut new_order = Vec::with_capacity(self.order.len());
            for &off in &self.order {
                let (fr, vr) = cfm_decode(&self.buf, off);
                let new_off = new_buf.len() as u32;
                write_varint(&mut new_buf, fr.end - fr.start);
                new_buf.extend_from_slice(&self.buf[fr]);
                write_varint(&mut new_buf, vr.end - vr.start);
                new_buf.extend_from_slice(&self.buf[vr]);
                new_order.push(new_off);
            }
            self.buf = new_buf;
            self.order = new_order;
            self.dead = 0;
            self.rehash(self.slots.len().max(8));
        } else if self.tombs * 4 >= self.slots.len() {
            self.rehash(self.slots.len().max(8));
        }
    }
}

/// Insertion-order iterator over a [`CompactFieldMap`].
#[allow(dead_code)]
pub struct CompactFieldMapIter<'a> {
    map: &'a CompactFieldMap,
    pos: usize,
}

#[allow(dead_code)]
impl<'a> Iterator for CompactFieldMapIter<'a> {
    type Item = (&'a [u8], &'a [u8]);
    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        let pair = self.map.get_index(self.pos)?;
        self.pos += 1;
        Some(pair)
    }

    #[inline]
    fn size_hint(&self) -> (usize, Option<usize>) {
        let rem = self.map.len().saturating_sub(self.pos);
        (rem, Some(rem))
    }
}

impl<'a> ExactSizeIterator for CompactFieldMapIter<'a> {}

/// (CrimsonHawk) Field-only insertion-order iterator over a [`CompactFieldMap`],
/// decoding just the field (no value varint/slice) per entry.
pub struct CompactFieldMapFieldIter<'a> {
    map: &'a CompactFieldMap,
    pos: usize,
}

impl<'a> Iterator for CompactFieldMapFieldIter<'a> {
    type Item = &'a [u8];
    fn next(&mut self) -> Option<Self::Item> {
        let f = self.map.field_at(self.pos)?;
        self.pos += 1;
        Some(f)
    }

    #[inline]
    fn size_hint(&self) -> (usize, Option<usize>) {
        let rem = self.map.len().saturating_sub(self.pos);
        (rem, Some(rem))
    }
}

impl<'a> ExactSizeIterator for CompactFieldMapFieldIter<'a> {}

/// (frankenredis-ideww) Member-only compact set for the hashtable-range set
/// encoding — a thin wrapper over [`CompactFieldMap`] (members map to an empty
/// value), so it inherits the arena+index compactness (vs the heavy `IndexSet`)
/// and O(1) membership while keeping `IndexSet`'s insertion-order semantics
/// byte-for-byte. Drop-in for the `IndexSet<SetMember>` surface used by
/// `GenericSet::Hash`.
#[derive(Clone, Debug, Default)]
pub struct CompactStrSet {
    inner: CompactFieldMap,
}

impl CompactStrSet {
    #[must_use]
    pub(crate) fn inner_heap_bytes(&self) -> usize {
        self.inner.inner_heap_bytes()
    }

    #[must_use]
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// (frankenredis-cfm-presize) Pre-sized empty set for `entries` inserts and
    /// ~`buf_bytes` of member payload — delegates to
    /// [`CompactFieldMap::with_capacity`] so the bulk unique-members build skips
    /// incremental `rehash`/realloc. Byte-identical to `new()` + the same inserts.
    #[must_use]
    pub(crate) fn with_capacity(entries: usize, buf_bytes: usize) -> Self {
        Self {
            inner: CompactFieldMap::with_capacity(entries, buf_bytes),
        }
    }

    /// Release capacity reserved past the live members (see
    /// [`CompactFieldMap::shrink_to_fit`]). Byte-identical membership + order.
    pub(crate) fn shrink_to_fit(&mut self) {
        self.inner.shrink_to_fit();
    }

    #[must_use]
    pub(crate) fn len(&self) -> usize {
        self.inner.len()
    }

    #[must_use]
    #[inline]
    pub(crate) fn contains(&self, member: &[u8]) -> bool {
        self.inner.contains_key(member)
    }

    #[inline]
    pub(crate) fn for_each_contains<M: AsRef<[u8]>>(&self, members: &[M], f: impl FnMut(bool)) {
        self.inner.for_each_contains(members, f);
    }

    #[must_use]
    pub(crate) fn get_index(&self, idx: usize) -> Option<&[u8]> {
        self.inner.field_at(idx)
    }

    /// Insert `member`; returns `true` if it was newly added (matches `IndexSet::insert`).
    pub(crate) fn insert(&mut self, member: &[u8]) -> bool {
        self.inner.insert(member, b"").is_none()
    }

    pub(crate) fn shift_remove(&mut self, member: &[u8]) -> bool {
        self.inner.shift_remove(member).is_some()
    }

    pub(crate) fn swap_remove(&mut self, member: &[u8]) -> bool {
        // (frankenredis-ym6ih) Members carry an empty value, so route through the
        // value-free `delete` (one probe, no allocation per remove).
        self.inner.delete(member)
    }

    /// Swap-remove the member at insertion-order position `idx` (matches
    /// `IndexSet::swap_remove_index`); powers SPOP/SRANDMEMBER.
    pub(crate) fn swap_remove_index(&mut self, idx: usize) -> Option<Vec<u8>> {
        self.inner.remove_index(idx).map(|(m, _)| m)
    }

    pub(crate) fn retain(&mut self, mut keep: impl FnMut(&[u8]) -> bool) {
        let survivors: Vec<Vec<u8>> = self
            .inner
            .iter()
            .filter(|(m, _)| keep(m))
            .map(|(m, _)| m.to_vec())
            .collect();
        let mut next = CompactFieldMap::new();
        for m in &survivors {
            next.insert(m, b"");
        }
        self.inner = next;
    }

    #[must_use]
    pub(crate) fn iter(&self) -> CompactStrSetIter<'_> {
        CompactStrSetIter {
            map: &self.inner,
            pos: 0,
        }
    }
}

/// Insertion-order iterator over a [`CompactStrSet`]. Yields member bytes via
/// the value-skipping `field_at` (members carry an empty value). (CrimsonHawk)
pub struct CompactStrSetIter<'a> {
    map: &'a CompactFieldMap,
    pos: usize,
}

impl<'a> Iterator for CompactStrSetIter<'a> {
    type Item = &'a [u8];
    fn next(&mut self) -> Option<Self::Item> {
        let m = self.map.field_at(self.pos)?;
        self.pos += 1;
        Some(m)
    }

    #[inline]
    fn size_hint(&self) -> (usize, Option<usize>) {
        let rem = self.map.len().saturating_sub(self.pos);
        (rem, Some(rem))
    }
}

impl<'a> ExactSizeIterator for CompactStrSetIter<'a> {}

/// (frankenredis-p8wd1) Compact storage for ONE stream entry's fields: an
/// ORDERED list of (field, value) byte pairs packed contiguously into a single
/// buffer (`[flen varint][field][vlen varint][value]` × count), instead of a
/// `Vec<(Vec<u8>,Vec<u8>)>` — which costs a 24-byte `Vec` header + a heap block
/// per field AND per value (~6 allocs / entry). Stream fields are an ordered
/// list (NO dedup — field names may repeat) read as a whole (XRANGE/XREAD), so
/// no key index is needed; mirrors redis's listpack-packed stream entry.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[allow(dead_code)] // wired into Value::Stream storage in a follow-up (frankenredis-p8wd1)
pub struct PackedStreamFields {
    buf: Vec<u8>,
    count: u32,
}

#[allow(dead_code)]
impl PackedStreamFields {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Pack an ordered list of (field, value) pairs.
    #[must_use]
    pub fn from_pairs<F: AsRef<[u8]>, V: AsRef<[u8]>>(pairs: &[(F, V)]) -> Self {
        let cap: usize = pairs
            .iter()
            .map(|(f, v)| f.as_ref().len() + v.as_ref().len() + 4)
            .sum();
        let mut buf = Vec::with_capacity(cap);
        for (f, v) in pairs {
            write_varint(&mut buf, f.as_ref().len());
            buf.extend_from_slice(f.as_ref());
            write_varint(&mut buf, v.as_ref().len());
            buf.extend_from_slice(v.as_ref());
        }
        Self {
            buf,
            count: u32::try_from(pairs.len()).unwrap_or(u32::MAX),
        }
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.count as usize
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.count == 0
    }

    /// Iterate the (field, value) pairs in insertion order, borrowed.
    #[must_use]
    pub fn iter(&self) -> PackedStreamFieldsIter<'_> {
        PackedStreamFieldsIter {
            buf: &self.buf,
            pos: 0,
        }
    }

    /// Materialize back to owned (field, value) pairs (the former representation).
    #[must_use]
    pub fn to_pairs(&self) -> Vec<(Vec<u8>, Vec<u8>)> {
        self.iter().map(|(f, v)| (f.to_vec(), v.to_vec())).collect()
    }
}

/// Borrowing iterator over a [`PackedStreamFields`]'s (field, value) pairs.
#[allow(dead_code)]
pub struct PackedStreamFieldsIter<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Iterator for PackedStreamFieldsIter<'a> {
    type Item = (&'a [u8], &'a [u8]);
    fn next(&mut self) -> Option<Self::Item> {
        if self.pos >= self.buf.len() {
            return None;
        }
        let (flen, p) = read_varint(self.buf, self.pos);
        let (fs, fe) = (p, p + flen);
        let (vlen, p2) = read_varint(self.buf, fe);
        let (vs, ve) = (p2, p2 + vlen);
        self.pos = ve;
        Some((&self.buf[fs..fe], &self.buf[vs..ve]))
    }
}

// ─────────────────────── packed stream LOG (arena per stream) ───────────────

const PACKED_STREAM_NODE_MAX_ENTRIES: usize = 100;

/// (frankenredis-p8wd1 step 3) A whole stream's entries stored as ONE shared
/// arena plus a sorted stream-node index, replacing
/// `BTreeMap<StreamId, PackedStreamFields>` (a separate heap allocation **and**
/// a 28-byte value — `Vec` header + count — *per entry*).
///
/// Each entry's fields are appended to `arena` in the exact
/// `[flen varint][field][vlen varint][value]` × count layout of
/// [`PackedStreamFields`], so the bytes (and therefore DUMP / DEBUG DIGEST /
/// XRANGE output) are byte-identical; only the *container* changes. The index
/// value shrinks from 28 bytes + a per-entry heap block to a 16-byte
/// [`FieldSpan`] into the shared arena. XADD appends (stream IDs are monotonic),
/// XDEL/XTRIM remove from the index and mark the freed span dead; the arena is
/// compacted once dead bytes exceed half its length.
///
/// Reads hand back a [`FieldsRef`] view whose `iter`/`to_pairs`/`len` mirror
/// `PackedStreamFields`, so the call sites are unchanged.
#[derive(Clone, Debug, Default)]
pub struct PackedStreamLog {
    arena: Vec<u8>,
    /// Non-tail nodes indexed by their first entry id. The active tail is kept
    /// separately so monotonic XADD mutates it without traversing the B-tree;
    /// arbitrary insert/remove operations temporarily fold the tail back into
    /// this exact general-purpose directory.
    nodes: std::collections::BTreeMap<(u64, u64), StreamNode>,
    tail: Option<StreamNode>,
    /// (frankenredis-p8wd1 step 4 / Redis SAMEFIELDS) Interned field NAMES for
    /// this stream, indexed by the per-entry `[field_idx]` written into the
    /// arena. Stream schemas are near-always stable, so each name is stored ONCE
    /// for the whole stream instead of repeated in every entry — for a
    /// 1000-entry stream with fields `user_id`/`event`/`ts` that turns ~3 names
    /// per entry into 3 names total + a 1-byte index per field. Bounded by the
    /// number of DISTINCT field names the stream has ever used (tiny + stable for
    /// normal schemas; it is append-only so indices stay valid across arena
    /// compaction — a churning schema is the only case it grows past the live
    /// set). NOT serialized — DUMP/RESTORE/DIGEST go through `to_pairs`, which
    /// reconstructs the names, so the observable bytes are unchanged.
    ///
    /// Stored as ONE arena plus spans rather than a `Box<[u8]>` per name. A
    /// varying-schema stream interns a name per entry, and a heap block each cost
    /// ~34,500 Ir/op of allocator time on a 400-entry RESTORE (800 names) before
    /// this, plus a per-block allocator header for every one of them. The arena is
    /// append-only for the same reason the dictionary is, so spans stay valid.
    dict: FieldDict,
    /// Bytes in `arena` belonging to removed/overwritten entries (compaction hint).
    dead: usize,
    len: usize,
}

/// Logical equality: the SAME ids in order with the SAME decoded (field, value)
/// pairs. (Two logs with equal content may differ in raw `arena`/`field_dict`
/// after compaction or different field-insertion order, so a derived `PartialEq`
/// would be wrong.)
impl PartialEq for PackedStreamLog {
    fn eq(&self, other: &Self) -> bool {
        self.len() == other.len()
            && self
                .iter()
                .zip(other.iter())
                .all(|((ia, fa), (ib, fb))| ia == ib && fa.to_pairs() == fb.to_pairs())
    }
}

#[derive(Clone, Copy, Debug)]
struct FieldSpan {
    /// Offset of this entry's packed bytes in the arena.
    off: usize,
    /// Length of the packed bytes.
    len: u32,
    /// Number of (field, value) pairs.
    count: u32,
}

#[derive(Clone, Debug)]
struct StreamNode {
    entries: Vec<StreamNodeEntry>,
}

#[derive(Clone, Copy, Debug)]
struct StreamNodeEntry {
    id: (u64, u64),
    span: FieldSpan,
}

impl StreamNode {
    #[cfg(any(test, feature = "bench-reference"))]
    fn with_entry(id: (u64, u64), span: FieldSpan) -> Self {
        Self::with_entry_cap(id, span, PACKED_STREAM_NODE_MAX_ENTRIES)
    }

    fn with_entry_cap(id: (u64, u64), span: FieldSpan, node_max_entries: usize) -> Self {
        let initial_cap = node_max_entries.clamp(1, 4);
        let mut entries = Vec::with_capacity(initial_cap);
        entries.push(StreamNodeEntry { id, span });
        Self { entries }
    }

    fn push_capped(&mut self, entry: StreamNodeEntry, node_max_entries: usize) {
        if self.entries.len() == self.entries.capacity() {
            let cap_limit = node_max_entries.clamp(1, PACKED_STREAM_NODE_MAX_ENTRIES);
            let remaining = cap_limit.saturating_sub(self.entries.len());
            if remaining > 0 {
                let grow_by = self.entries.len().max(4).min(remaining);
                self.entries.reserve_exact(grow_by);
            }
        }
        self.entries.push(entry);
    }

    fn first_id(&self) -> Option<(u64, u64)> {
        self.entries.first().map(|entry| entry.id)
    }

    fn last_id(&self) -> Option<(u64, u64)> {
        self.entries.last().map(|entry| entry.id)
    }

    fn position(&self, id: (u64, u64)) -> Result<usize, usize> {
        self.entries.binary_search_by_key(&id, |entry| entry.id)
    }
}

/// The stream's field-name dictionary: one append-only arena plus a span per name.
///
/// A `Box<[u8]>` per name cost a heap block each -- ~34,500 Ir/op of allocator time
/// on a 400-entry varying-schema RESTORE (800 names), plus a per-block allocator
/// header for every one. Keeping it as ONE type rather than two loose fields also
/// keeps [`FieldsRef`] at a single pointer: two slices would make every borrowed
/// view 16 bytes wider, which the READ path pays on every save.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FieldDict {
    arena: Vec<u8>,
    spans: Vec<(u32, u32)>,
}

impl FieldDict {
    /// `#[inline(always)]`: this is the READ path -- every field of every entry on
    /// every save goes through it, and out of line it costs an extra load per
    /// field, measured at +0.4 pct on a 200-key stream reload.
    #[inline(always)]
    #[must_use]
    fn get(&self, index: usize) -> &[u8] {
        self.spans.get(index).map_or(&[][..], |&(off, len)| {
            let start = off as usize;
            &self.arena[start..start + len as usize]
        })
    }

    fn position(&self, name: &[u8]) -> Option<usize> {
        (0..self.spans.len()).find(|&i| self.get(i) == name)
    }

    /// Append a name and return its index, which is what the entry arena stores.
    /// (BlackThrush 2026-08-26) Pre-size for `names` total entries.
    ///
    /// The dictionary had NO hint at all while everything around it had one:
    /// `from_sorted_entries_impl` reserves the VALUE arena from `arena_hint` and the
    /// index from `field_hint`, but `FieldDict`'s own `spans` grew 0 -> 800 and its
    /// `arena` 0 -> ~4,800 B on a 400-entry varying-schema stream. That is
    /// ~log2(800) reallocations EACH, every one copying everything accumulated so
    /// far -- measured at 12,665 Ir/op across ~34 grow/alloc calls in the builder.
    /// The same accumulating-buffer bug already fixed at four other levels here
    /// (per-entry, per-node, per-record vectors, and the index's table capacity).
    ///
    /// The arena is sized by EXTRAPOLATING from the names already interned rather
    /// than by guessing a constant width: the caller only fires this once it holds
    /// `RESERVE_AFTER` real names, so their mean length is evidence, not a guess.
    ///
    /// Capacity only. Contents, first-seen order and every assigned index are
    /// untouched, so the emitted bytes are identical.
    ///
    /// `#[cold] #[inline(never)]` is LOAD-BEARING, not a hint. This fires ONCE per
    /// build but is reached from `intern_indexed`, which runs once per FIELD (800
    /// times per op on the shape this exists for). Inlined, it grew `intern_indexed`
    /// past LLVM's inline threshold and the whole function -- plus
    /// `HashMap::rustc_entry` behind it -- stopped being inlined into
    /// `from_sorted_entries_impl`. Measured: `intern_indexed` 0 -> 79,431.9 and
    /// `rustc_entry` 0 -> 61,047.2 Ir/op appearing as separate frames, for
    /// +4.26 pct on the arm (745,824.7 -> 777,623.6 instr/op, six certified draws).
    /// The lost inlining cost 2.5x what the saved allocations were worth.
    #[cold]
    #[inline(never)]
    fn reserve(&mut self, names: usize) {
        let have = self.spans.len();
        if names <= have {
            return;
        }
        let more = names - have;
        self.spans.reserve(more);
        if have > 0 {
            let mean = self.arena.len().div_ceil(have);
            self.arena.reserve(mean.saturating_mul(more));
        }
    }

    fn push(&mut self, name: &[u8]) -> usize {
        let off = u32::try_from(self.arena.len()).unwrap_or(u32::MAX);
        let len = u32::try_from(name.len()).unwrap_or(u32::MAX);
        self.arena.extend_from_slice(name);
        self.spans.push((off, len));
        self.spans.len() - 1
    }
}

/// A borrowed view over one entry's packed fields. The arena holds
/// `[field_idx varint][vlen varint][value]` per field; the field NAME is
/// recovered from the owning log's `field_dict`. Mirrors the read surface of
/// [`PackedStreamFields`] so stream call sites need no change.
#[derive(Clone, Copy)]
pub struct FieldsRef<'a> {
    buf: &'a [u8],
    dict: &'a FieldDict,
    count: u32,
}

impl<'a> FieldsRef<'a> {
    #[must_use]
    pub fn len(&self) -> usize {
        self.count as usize
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.count == 0
    }

    /// Iterate the (field, value) pairs in insertion order, borrowed.
    #[must_use]
    pub fn iter(&self) -> FieldsRefIter<'a> {
        FieldsRefIter {
            buf: self.buf,
            dict: self.dict,
            pos: 0,
        }
    }

    /// Materialize to owned (field, value) pairs.
    #[must_use]
    pub fn to_pairs(self) -> Vec<(Vec<u8>, Vec<u8>)> {
        self.iter().map(|(f, v)| (f.to_vec(), v.to_vec())).collect()
    }
}

/// Borrowing iterator over a [`FieldsRef`]'s (field, value) pairs. Decodes
/// `[field_idx][vlen][value]` and resolves the name via the field dict.
pub struct FieldsRefIter<'a> {
    buf: &'a [u8],
    dict: &'a FieldDict,
    pos: usize,
}

impl<'a> Iterator for FieldsRefIter<'a> {
    type Item = (&'a [u8], &'a [u8]);
    // (BlackThrush 2026-08-26) `#[inline(always)]`, not `#[inline]`: 24,000
    // out-of-line calls per 200-key stream DEBUG RELOAD, one per field, and the
    // plain hint is declined for bodies this size (9d7be9b44 measured the hint at
    // 0.1 pct with the call count unchanged).
    #[inline(always)]
    fn next(&mut self) -> Option<Self::Item> {
        if self.pos >= self.buf.len() {
            return None;
        }
        let (idx, p) = read_varint(self.buf, self.pos);
        let (vlen, p2) = read_varint(self.buf, p);
        let (vs, ve) = (p2, p2 + vlen);
        self.pos = ve;
        let name: &[u8] = self.dict.get(idx);
        Some((name, &self.buf[vs..ve]))
    }
}

impl PackedStreamLog {
    pub(crate) fn macro_node_ids(&self) -> impl Iterator<Item = (u64, u64)> + '_ {
        self.nodes
            .keys()
            .copied()
            .chain(self.tail.as_ref().and_then(StreamNode::first_id))
    }

    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn inner_heap_bytes(&self) -> usize {
        let arena_bytes = mimalloc_size_class(self.arena.capacity());
        let tail_bytes = self.tail.as_ref().map_or(0, |node| {
            mimalloc_size_class(
                node.entries
                    .capacity()
                    .saturating_mul(std::mem::size_of::<StreamNodeEntry>()),
            )
        });
        let mut nodes_bytes = 0usize;
        if !self.nodes.is_empty() {
            let btree_nodes = self.nodes.len().div_ceil(8);
            nodes_bytes = btree_nodes.saturating_mul(mimalloc_size_class(
                11 * (std::mem::size_of::<(u64, u64)>() + std::mem::size_of::<StreamNode>())
                    + 12 * std::mem::size_of::<usize>(),
            ));
            for node in self.nodes.values() {
                nodes_bytes = nodes_bytes.saturating_add(mimalloc_size_class(
                    node.entries
                        .capacity()
                        .saturating_mul(std::mem::size_of::<StreamNodeEntry>()),
                ));
            }
        }
        let dict_bytes =
            mimalloc_size_class(self.dict.arena.capacity()).saturating_add(mimalloc_size_class(
                self.dict
                    .spans
                    .capacity()
                    .saturating_mul(std::mem::size_of::<(u32, u32)>()),
            ));
        arena_bytes
            .saturating_add(tail_bytes)
            .saturating_add(nodes_bytes)
            .saturating_add(dict_bytes)
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.len
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    #[inline]
    fn span_slice(&self, span: &FieldSpan) -> FieldsRef<'_> {
        FieldsRef {
            buf: &self.arena[span.off..span.off + span.len as usize],
            dict: &self.dict,
            count: span.count,
        }
    }

    /// Bulk-build interning with an O(1) index instead of [`Self::intern_field`]'s
    /// linear scan.
    ///
    /// Produces the SAME dictionary: a name absent from the index is pushed, so the
    /// dictionary keeps first-seen order and every index matches what the scan would
    /// have returned. Only the lookup changes, never the result.
    fn intern_indexed<'a>(
        dict: &mut FieldDict,
        index: &mut std::collections::HashMap<&'a [u8], usize, foldhash::quality::RandomState>,
        name: &'a [u8],
        hint: usize,
    ) -> usize {
        // ONE hash, not two. `get` then `insert` hashes the name twice on a miss,
        // and on the shape this index exists for -- every entry carrying a new
        // field name -- EVERY lookup is a miss. Measured at 84,453 Ir/op in this
        // function plus 82,842 in `HashMap::insert`, 17.8 pct of a varying-schema
        // stream RESTORE.
        // Reserve only once the names are KNOWN to vary. Firing on the first name
        // would size the table from `hint` for a stream whose dictionary ends up
        // holding two entries -- measured at +0.23 pct on the SAMEFIELDS shape,
        // which is most streams. Waiting until the ninth DISTINCT name costs the
        // varying case three cheap early doublings and costs the common case
        // nothing.
        const RESERVE_AFTER: usize = 8;
        if index.len() == RESERVE_AFTER && hint > RESERVE_AFTER && index.capacity() < hint {
            // ONE growth for the whole build. Inserting `hint` names into a map that
            // starts empty rehashes everything already in it at each of ~log2(hint)
            // doublings -- measured at 63,668 Ir/op, 7.3 pct of a varying-schema
            // stream RESTORE, in `RawTable::reserve_rehash`. The reserve happens on
            // the first name that actually REACHES the index, so a stream whose
            // names repeat (answered by the address cache above) never allocates a
            // table sized for names it does not have.
            index.reserve(hint - RESERVE_AFTER);
            // The dictionary accumulates on exactly the same schedule and had no
            // hint at all. Same gate on purpose: a stream whose names repeat is
            // answered by the address cache and never reaches here, so it does not
            // get a dictionary sized for names it does not have. The disclosed trade
            // is unchanged from the index reserve above -- a stream with just over
            // RESERVE_AFTER distinct names among many pairs over-reserves both.
            dict.reserve(hint);
        }
        match index.entry(name) {
            std::collections::hash_map::Entry::Occupied(slot) => *slot.get(),
            std::collections::hash_map::Entry::Vacant(slot) => {
                let i = dict.push(name);
                *slot.insert(i)
            }
        }
    }

    /// Return the index of `name` in the field dict, appending it if new. Linear
    /// scan: stream field-name cardinality is small and stable in practice.
    fn intern_field(&mut self, name: &[u8]) -> usize {
        self.dict
            .position(name)
            .unwrap_or_else(|| self.dict.push(name))
    }

    fn node_key_for(&self, id: (u64, u64)) -> Option<(u64, u64)> {
        self.nodes
            .range(..=id)
            .next_back()
            .and_then(|(key, node)| node.position(id).is_ok().then_some(*key))
    }

    fn flush_tail(&mut self) {
        let Some(node) = self.tail.take() else {
            return;
        };
        let key = node
            .first_id()
            .expect("active stream tail contains at least one entry");
        assert!(
            self.nodes.insert(key, node).is_none(),
            "active stream tail is absent from the completed-node directory"
        );
    }

    fn restore_tail(&mut self) {
        if self.tail.is_none() {
            self.tail = self.nodes.pop_last().map(|(_, node)| node);
        }
    }

    fn insert_new_span(&mut self, id: (u64, u64), span: FieldSpan, node_max_entries: usize) {
        let node_max = node_max_entries.max(1);
        if self.nodes.is_empty() {
            self.nodes
                .insert(id, StreamNode::with_entry_cap(id, span, node_max));
            self.len += 1;
            return;
        }

        if let Some(key) = self.nodes.range(..=id).next_back().map(|(key, _)| *key) {
            let node_len = self.nodes.get(&key).map_or(0, |node| node.entries.len());
            let node_last = self.nodes.get(&key).and_then(StreamNode::last_id);
            if node_last.is_some_and(|last_id| id > last_id) {
                if node_len >= node_max {
                    self.nodes
                        .insert(id, StreamNode::with_entry_cap(id, span, node_max));
                } else if let Some(node) = self.nodes.get_mut(&key) {
                    node.entries.push(StreamNodeEntry { id, span });
                }
                self.len += 1;
                return;
            }

            let mut node = self.nodes.remove(&key).expect("node key came from map");
            let pos = node
                .position(id)
                .expect_err("new stream id was checked absent before insertion");
            node.entries.insert(pos, StreamNodeEntry { id, span });
            self.reinsert_node_after_insert(node, pos, node_max);
            self.len += 1;
            return;
        }

        let first_key = self
            .nodes
            .keys()
            .next()
            .copied()
            .expect("non-empty stream index has a first node");
        let mut node = self.nodes.remove(&first_key).expect("first key exists");
        node.entries.insert(0, StreamNodeEntry { id, span });
        self.reinsert_node_after_insert(node, 0, node_max);
        self.len += 1;
    }

    fn reinsert_node_after_insert(
        &mut self,
        mut node: StreamNode,
        inserted_pos: usize,
        node_max_entries: usize,
    ) {
        let node_max = node_max_entries.max(1);
        if node.entries.len() > node_max {
            let split_at = if inserted_pos == node.entries.len() - 1 {
                node_max
            } else {
                node.entries.len() / 2
            };
            let right_entries = node.entries.split_off(split_at);
            let right = StreamNode {
                entries: right_entries,
            };
            if let Some(left_key) = node.first_id() {
                self.nodes.insert(left_key, node);
            }
            let right_key = right
                .first_id()
                .expect("split right node contains at least one entry");
            self.nodes.insert(right_key, right);
        } else {
            let key = node
                .first_id()
                .expect("reinserted stream node contains at least one entry");
            self.nodes.insert(key, node);
        }
    }

    fn insert_span_fallback(
        &mut self,
        id: (u64, u64),
        span: FieldSpan,
        node_max_entries: usize,
    ) -> bool {
        self.flush_tail();
        let replaced = if let Some(key) = self.node_key_for(id) {
            let old_len = {
                let node = self.nodes.get_mut(&key).expect("node key came from map");
                let pos = node.position(id).expect("node contains requested id");
                let old = std::mem::replace(&mut node.entries[pos].span, span);
                old.len as usize
            };
            self.dead += old_len;
            self.maybe_compact();
            true
        } else {
            self.insert_new_span(id, span, node_max_entries);
            false
        };
        self.restore_tail();
        replaced
    }

    /// Insert/overwrite `id`'s fields (packed into the arena). Returns `true` if
    /// an entry with this id already existed (whose old bytes are now dead).
    pub fn insert<F: AsRef<[u8]>, V: AsRef<[u8]>>(
        &mut self,
        id: (u64, u64),
        pairs: &[(F, V)],
    ) -> bool {
        self.insert_with_node_max(id, pairs, PACKED_STREAM_NODE_MAX_ENTRIES)
    }

    /// Insert/overwrite `id`'s fields while honoring the caller's configured
    /// `stream-node-max-entries` boundary for newly grown/created nodes.
    pub fn insert_with_node_max<F: AsRef<[u8]>, V: AsRef<[u8]>>(
        &mut self,
        id: (u64, u64),
        pairs: &[(F, V)],
        node_max_entries: usize,
    ) -> bool {
        let node_max = node_max_entries.max(1);
        let off = self.arena.len();
        for (f, v) in pairs {
            let idx = self.intern_field(f.as_ref());
            write_varint(&mut self.arena, idx);
            write_varint(&mut self.arena, v.as_ref().len());
            self.arena.extend_from_slice(v.as_ref());
        }
        let span = FieldSpan {
            off,
            len: u32::try_from(self.arena.len() - off).unwrap_or(u32::MAX),
            count: u32::try_from(pairs.len()).unwrap_or(u32::MAX),
        };

        // XADD appends IDs strictly above the stream watermark. Keep that active
        // tail outside the B-tree so 99 of every 100 default-sized appends only
        // touch the tail Vec. Direct callers that overwrite, insert out of order,
        // or remove entries fold the tail into the exact B-tree fallback first.
        if self.tail.is_none() {
            debug_assert!(self.nodes.is_empty());
            self.tail = Some(StreamNode::with_entry_cap(id, span, node_max));
            self.len += 1;
            return false;
        }

        let mut strictly_after_last = false;
        let appended_to_last = {
            let node = self.tail.as_mut().expect("stream tail is non-empty");
            let last_id = node
                .last_id()
                .expect("the active stream tail contains at least one entry");
            if id > last_id {
                strictly_after_last = true;
                if node.entries.len() < node_max {
                    node.push_capped(StreamNodeEntry { id, span }, node_max);
                    true
                } else {
                    false
                }
            } else {
                false
            }
        };
        if appended_to_last {
            self.len += 1;
            return false;
        }
        if strictly_after_last {
            let full_tail = self
                .tail
                .replace(StreamNode::with_entry_cap(id, span, node_max))
                .expect("stream tail is non-empty");
            let key = full_tail
                .first_id()
                .expect("promoted stream node contains at least one entry");
            assert!(
                self.nodes.insert(key, full_tail).is_none(),
                "promoted stream node key is unique"
            );
            self.len += 1;
            return false;
        }

        self.insert_span_fallback(id, span, node_max)
    }

    /// Exact pre-monotonic-tier insertion, retained only for same-binary benchmark/test proof.
    #[cfg(any(test, feature = "bench-reference"))]
    pub fn bench_insert_fallback<F: AsRef<[u8]>, V: AsRef<[u8]>>(
        &mut self,
        id: (u64, u64),
        pairs: &[(F, V)],
    ) -> bool {
        let off = self.arena.len();
        for (f, v) in pairs {
            let idx = self.intern_field(f.as_ref());
            write_varint(&mut self.arena, idx);
            write_varint(&mut self.arena, v.as_ref().len());
            self.arena.extend_from_slice(v.as_ref());
        }
        let span = FieldSpan {
            off,
            len: u32::try_from(self.arena.len() - off).unwrap_or(u32::MAX),
            count: u32::try_from(pairs.len()).unwrap_or(u32::MAX),
        };
        self.insert_span_fallback(id, span, PACKED_STREAM_NODE_MAX_ENTRIES)
    }

    #[cfg(any(test, feature = "bench-reference"))]
    #[doc(hidden)]
    #[must_use]
    #[allow(clippy::type_complexity)]
    pub fn bench_node_layout(&self) -> Vec<((u64, u64), Vec<(u64, u64)>)> {
        self.nodes
            .values()
            .chain(self.tail.iter())
            .map(|node| {
                (
                    node.first_id()
                        .expect("stream directory contains only non-empty nodes"),
                    node.entries.iter().map(|entry| entry.id).collect(),
                )
            })
            .collect()
    }

    /// Bulk-build a log from entries supplied in **strictly id-ascending** order
    /// (the RESTORE / RDB-load case — upstream serializes stream entries sorted).
    /// Produces an arena / `field_dict` / node index byte-identical to inserting
    /// the same entries one at a time, but in O(n): the node index is filled in
    /// `PACKED_STREAM_NODE_MAX_ENTRIES`-sized chunks — the exact boundary
    /// [`Self::insert_new_span`]'s append branch produces — with no per-entry
    /// `BTreeMap` range lookup or in-node binary search (`node_key_for`, the
    /// stream-RESTORE hot path). Shared by the RESTORE command and the RDB-file /
    /// DEBUG RELOAD loader. The caller MUST guarantee strictly-increasing ids;
    /// verify first and fall back to per-entry [`Self::insert`] otherwise (that
    /// path tolerates reordering / overwrites).
    #[must_use]
    pub fn from_sorted_entries<'a, F, V, I>(entries: I) -> Self
    where
        F: AsRef<[u8]> + 'a,
        V: AsRef<[u8]> + 'a,
        I: IntoIterator<Item = ((u64, u64), &'a [(F, V)])>,
    {
        Self::from_sorted_entries_impl::<F, V, I, false>(entries, 0, 0)
    }

    /// Same builder, for callers whose entries present the SAME field-name buffers
    /// over and over -- the borrowed RESTORE decode, where every entry's `j`-th
    /// name is a `Cow::Borrowed` of the one master name in the macro-node listpack.
    ///
    /// Enabling the address cache is a caller's choice rather than something this
    /// function detects, because the cache can only pay when the buffers actually
    /// repeat. The RDB loader hands over separately-allocated `Vec`s that can never
    /// hit, and MEASURED +0.94 pct (four-slot scan) / +0.62 pct (single compare) on
    /// the reload arm when it was made to pay for the lookup anyway.
    ///
    /// `arena_hint` is the number of payload bytes the entries will append (varint
    /// field index + varint value length + value, per field). The arena otherwise
    /// grows from EMPTY across every append, and a growth on a buffer that
    /// accumulates copies the whole buffer, not one element. Capacity never affects
    /// content, so a wrong hint costs at most one growth. Pass 0 for "unknown".
    #[must_use]
    pub fn from_sorted_entries_repeated_fields<'a, F, V, I>(
        entries: I,
        arena_hint: usize,
        field_hint: usize,
    ) -> Self
    where
        F: AsRef<[u8]> + 'a,
        V: AsRef<[u8]> + 'a,
        I: IntoIterator<Item = ((u64, u64), &'a [(F, V)])>,
    {
        Self::from_sorted_entries_impl::<F, V, I, true>(entries, arena_hint, field_hint)
    }

    fn from_sorted_entries_impl<'a, F, V, I, const CACHE_FIELDS: bool>(
        entries: I,
        arena_hint: usize,
        field_hint: usize,
    ) -> Self
    where
        F: AsRef<[u8]> + 'a,
        V: AsRef<[u8]> + 'a,
        I: IntoIterator<Item = ((u64, u64), &'a [(F, V)])>,
    {
        let mut log = Self::new();
        log.arena.reserve(arena_hint);
        let mut node_entries: Vec<StreamNodeEntry> = Vec::with_capacity(4);
        let mut node_first: Option<(u64, u64)> = None;
        let mut total = 0usize;
        // Field names repeat verbatim across entries: upstream sets its SAMEFIELDS
        // flag whenever consecutive entries share them, so a 40-entry two-field
        // stream presents the SAME two names 40 times each. `intern_field` linearly
        // scans the dictionary comparing byte slices, and comparing two-byte names
        // that way is a libc `memcmp` CALL -- measured at 118 of the 133 memcmp
        // calls per stream RESTORE.
        //
        // The cache is keyed on the name's ADDRESS, not its bytes. That is sound
        // here and only here: every `&'a [(F, V)]` this iterator yields outlives the
        // whole call, so all field buffers are simultaneously live, and two live
        // objects cannot share an address. A (ptr, len) hit therefore means the very
        // same object, hence the same bytes. Dictionary indices are stable once
        // assigned (`intern_field` only ever pushes), so a cached index cannot go
        // stale. Instantiations whose fields are separately-owned `Vec`s simply miss
        // and fall through -- correct, just no saving.
        //
        // Keyed by the field's POSITION in the entry, so a hit is ONE comparison.
        // Under SAMEFIELDS the j-th field of every entry is always the j-th master
        // name, so position is exactly the right key; a scan over recently-seen
        // names would instead pay its full width on every miss. That matters
        // because the OWNED instantiation (the RDB loader, whose fields are
        // separately allocated `Vec`s) can never hit: a four-slot scan cost it
        // +0.94 pct, where a single compare is inside its noise.
        //
        // Positions past the cache alias onto earlier slots. That only ever costs a
        // miss -- correctness rests on the (ptr, len) check, never on the slot.
        const FIELD_CACHE: usize = 8;
        // `usize::MAX` length never matches a real slice, so an unused slot misses.
        let mut field_cache: [(usize, usize, usize); FIELD_CACHE] =
            [(0, usize::MAX, 0); FIELD_CACHE];

        // (BlackThrush 2026-08-26) `intern_field` LINEAR-SCANS the field dictionary,
        // so a stream whose entries carry DIFFERENT field names -- upstream's
        // SAMEFIELDS flag off, which any varying schema produces -- interns in
        // O(distinct^2). Measured on a 400-entry stream RESTORE with 800 distinct
        // names: 319,600 `memcmp` calls per op, `__memcmp_avx2_movbe` at 61.44 pct
        // of the WHOLE operation, and 51.93x vs live Redis 7.2.4. The cost is
        // quadratic, so it is invisible at the 2-field shape every other
        // measurement here used (3.14x) and ruinous past a few hundred names.
        //
        // This index is LOCAL to the bulk build: the stored `field_dict` keeps its
        // first-seen order and its layout, so the arena's varint indices -- and the
        // bytes this produces -- are unchanged. `HashMap::new` does not allocate, so
        // a stream whose names repeat never pays for it; the address cache above
        // answers those without reaching here.
        // foldhash, not std's SipHash. With 800 distinct names the default hasher
        // was 28.4 pct of this operation -- `sip::Hasher::write` 216,719 Ir/op plus
        // `hash_one::<&&[u8]>` 165,816 -- which is the cost of hashing short keys
        // with a hash built for a different threat model. `foldhash::quality` is
        // what `KeyDict` already uses for the keyspace itself, and it stays
        // randomised per instance, so a field name arriving from an RDB payload
        // cannot be used to force collisions.
        let mut dict_index: std::collections::HashMap<
            &'a [u8],
            usize,
            foldhash::quality::RandomState,
        > = std::collections::HashMap::default();
        for (id, pairs) in entries {
            let off = log.arena.len();
            for (pos, (f, v)) in pairs.iter().enumerate() {
                let name = f.as_ref();
                let idx = if CACHE_FIELDS {
                    let (name_ptr, name_len) = (name.as_ptr() as usize, name.len());
                    let slot = pos % FIELD_CACHE;
                    let cached = field_cache[slot];
                    if cached.0 == name_ptr && cached.1 == name_len {
                        cached.2
                    } else {
                        let fresh =
                            Self::intern_indexed(&mut log.dict, &mut dict_index, name, field_hint);
                        field_cache[slot] = (name_ptr, name_len, fresh);
                        fresh
                    }
                } else {
                    Self::intern_indexed(&mut log.dict, &mut dict_index, name, field_hint)
                };
                write_varint_index(&mut log.arena, idx);
                write_varint(&mut log.arena, v.as_ref().len());
                log.arena.extend_from_slice(v.as_ref());
            }
            let span = FieldSpan {
                off,
                len: u32::try_from(log.arena.len() - off).unwrap_or(u32::MAX),
                count: u32::try_from(pairs.len()).unwrap_or(u32::MAX),
            };
            node_first.get_or_insert(id);
            node_entries.push(StreamNodeEntry { id, span });
            total += 1;
            if node_entries.len() == PACKED_STREAM_NODE_MAX_ENTRIES {
                let key = node_first.take().expect("node_first set on first push");
                let full = std::mem::replace(&mut node_entries, Vec::with_capacity(4));
                log.nodes.insert(key, StreamNode { entries: full });
            }
        }
        if let Some(key) = node_first {
            log.nodes.insert(
                key,
                StreamNode {
                    entries: node_entries,
                },
            );
        }
        log.len = total;
        log.restore_tail();
        log
    }

    #[must_use]
    pub fn get(&self, id: (u64, u64)) -> Option<FieldsRef<'_>> {
        if let Some(node) = self.tail.as_ref()
            && let Ok(pos) = node.position(id)
        {
            return Some(self.span_slice(&node.entries[pos].span));
        }
        let key = self.node_key_for(id)?;
        let node = self.nodes.get(&key)?;
        let pos = node.position(id).ok()?;
        Some(self.span_slice(&node.entries[pos].span))
    }

    #[must_use]
    pub fn contains_key(&self, id: (u64, u64)) -> bool {
        self.tail
            .as_ref()
            .is_some_and(|node| node.position(id).is_ok())
            || self.node_key_for(id).is_some()
    }

    /// Remove `id`; returns `true` if it existed. The freed span is marked dead
    /// and the arena compacted once dead bytes exceed half its length.
    pub fn remove(&mut self, id: (u64, u64)) -> bool {
        if let Some(position) = self.tail.as_ref().and_then(|node| node.position(id).ok()) {
            let removed = self
                .tail
                .as_mut()
                .expect("stream tail is present")
                .entries
                .remove(position);
            self.len -= 1;
            self.dead += removed.span.len as usize;
            if self
                .tail
                .as_ref()
                .is_some_and(|node| node.entries.is_empty())
            {
                self.tail = self.nodes.pop_last().map(|(_, node)| node);
            }
            self.maybe_compact();
            return true;
        }

        let Some(key) = self.node_key_for(id) else {
            return false;
        };
        let mut node = self.nodes.remove(&key).expect("node key came from map");
        let pos = node.position(id).expect("node contains requested id");
        let removed = node.entries.remove(pos);
        self.len -= 1;
        self.dead += removed.span.len as usize;
        if let Some(new_key) = node.first_id() {
            self.nodes.insert(new_key, node);
        }
        self.maybe_compact();
        true
    }

    /// Remove exactly `count` oldest entries from the head of the stream while
    /// preserving the remaining partial head node's boundary (matching Redis's
    /// radix-tree listpack head trimming in `t_stream.c::streamTrim`).
    pub fn trim_front_exact(&mut self, count: usize) -> usize {
        let target = count.min(self.len);
        if target == 0 {
            return 0;
        }
        let mut remaining = target;
        while remaining > 0 {
            if let Some((_, mut head)) = self.nodes.pop_first() {
                if head.entries.len() <= remaining {
                    for entry in &head.entries {
                        self.dead += entry.span.len as usize;
                    }
                    remaining -= head.entries.len();
                } else {
                    for entry in head.entries.drain(..remaining) {
                        self.dead += entry.span.len as usize;
                    }
                    remaining = 0;
                    if let Some(new_key) = head.first_id() {
                        self.nodes.insert(new_key, head);
                    }
                }
            } else if let Some(tail) = self.tail.as_mut() {
                if tail.entries.len() <= remaining {
                    for entry in &tail.entries {
                        self.dead += entry.span.len as usize;
                    }
                    remaining -= tail.entries.len();
                    self.tail = None;
                } else {
                    for entry in tail.entries.drain(..remaining) {
                        self.dead += entry.span.len as usize;
                    }
                    remaining = 0;
                }
            } else {
                break;
            }
        }
        let removed = target - remaining;
        self.len -= removed;
        if removed > 0 {
            self.maybe_compact();
        }
        removed
    }

    /// Approximate (`~`) MAXLEN trim: remove whole head nodes while the
    /// remaining entry count stays `>= max_len` and `removed + node_len <= limit`.
    pub fn trim_maxlen_approx(&mut self, max_len: usize, limit: Option<usize>) -> usize {
        if self.len <= max_len {
            return 0;
        }
        let mut removed = 0usize;
        while let Some(node_len) = self
            .nodes
            .values()
            .next()
            .or(self.tail.as_ref())
            .map(|node| node.entries.len())
        {
            if limit.is_some_and(|lim| removed.saturating_add(node_len) > lim) {
                break;
            }
            if self.len.saturating_sub(node_len) < max_len {
                break;
            }
            let popped = if !self.nodes.is_empty() {
                self.nodes.pop_first().map(|(_, node)| node)
            } else {
                self.tail.take()
            };
            let Some(node) = popped else {
                break;
            };
            for entry in &node.entries {
                self.dead += entry.span.len as usize;
            }
            self.len -= node_len;
            removed += node_len;
        }
        if removed > 0 {
            self.maybe_compact();
        }
        removed
    }

    /// Approximate (`~`) MINID trim: remove whole head nodes while each head
    /// node's last ID is `< min_id` and `removed + node_len <= limit`.
    pub fn trim_minid_approx(&mut self, min_id: (u64, u64), limit: Option<usize>) -> usize {
        if self.first_id().is_none_or(|first_id| first_id >= min_id) {
            return 0;
        }
        let mut removed = 0usize;
        while let Some((node_len, last_id)) = self
            .nodes
            .values()
            .next()
            .or(self.tail.as_ref())
            .and_then(|node| node.last_id().map(|last| (node.entries.len(), last)))
        {
            if limit.is_some_and(|lim| removed.saturating_add(node_len) > lim) {
                break;
            }
            if last_id >= min_id {
                break;
            }
            let popped = if !self.nodes.is_empty() {
                self.nodes.pop_first().map(|(_, node)| node)
            } else {
                self.tail.take()
            };
            let Some(node) = popped else {
                break;
            };
            for entry in &node.entries {
                self.dead += entry.span.len as usize;
            }
            self.len -= node_len;
            removed += node_len;
        }
        if removed > 0 {
            self.maybe_compact();
        }
        removed
    }

    #[must_use]
    pub fn last_id(&self) -> Option<(u64, u64)> {
        self.tail
            .as_ref()
            .and_then(StreamNode::last_id)
            .or_else(|| {
                self.nodes
                    .values()
                    .next_back()
                    .and_then(StreamNode::last_id)
            })
    }

    #[must_use]
    pub fn first_id(&self) -> Option<(u64, u64)> {
        self.nodes
            .values()
            .next()
            .and_then(StreamNode::first_id)
            .or_else(|| self.tail.as_ref().and_then(StreamNode::first_id))
    }

    /// Smallest id with its fields (BTreeMap-compatible).
    #[must_use]
    pub fn first_key_value(&self) -> Option<(&(u64, u64), FieldsRef<'_>)> {
        self.nodes
            .values()
            .next()
            .or(self.tail.as_ref())
            .and_then(|node| node.entries.first())
            .map(|entry| (&entry.id, self.span_slice(&entry.span)))
    }

    /// Largest id with its fields (BTreeMap-compatible).
    #[must_use]
    pub fn last_key_value(&self) -> Option<(&(u64, u64), FieldsRef<'_>)> {
        self.tail
            .as_ref()
            .or_else(|| self.nodes.values().next_back())
            .and_then(|node| node.entries.last())
            .map(|entry| (&entry.id, self.span_slice(&entry.span)))
    }

    /// Iterate `(&id, FieldsRef)` in ascending id order.
    pub fn iter(&self) -> impl DoubleEndedIterator<Item = (&(u64, u64), FieldsRef<'_>)> {
        self.nodes
            .values()
            .chain(self.tail.iter())
            .flat_map(move |node| {
                node.entries
                    .iter()
                    .map(move |entry| (&entry.id, self.span_slice(&entry.span)))
            })
    }

    /// Direct ascending traversal over `(id, &[(field, value)])` without nested
    /// `Chain`/`FlatMap`/`FlattenCompat` iterator state machines or per-entry
    /// heap allocations (uses an 8-element stack buffer with overflow fallback).
    pub fn try_for_each_entry_fields<'a, F>(&'a self, mut f: F) -> Option<()>
    where
        F: FnMut((u64, u64), &[(&'a [u8], &'a [u8])]) -> Option<()>,
    {
        let mut small = [(&[][..], &[][..]); 8];
        let mut overflow: Vec<(&'a [u8], &'a [u8])> = Vec::new();
        let arena = self.arena.as_slice();
        let dict = &self.dict;
        let mut visit_node = |node: &'a StreamNode| -> Option<()> {
            for entry in &node.entries {
                let slice = &arena[entry.span.off..entry.span.off + entry.span.len as usize];
                let mut pos = 0usize;
                let mut n = 0usize;
                let mut use_overflow = false;
                while pos < slice.len() {
                    let (idx, p) = read_varint(slice, pos);
                    let (vlen, p2) = read_varint(slice, p);
                    let ve = p2 + vlen;
                    pos = ve;
                    let pair = (dict.get(idx), &slice[p2..ve]);
                    if !use_overflow {
                        if n < small.len() {
                            small[n] = pair;
                            n += 1;
                        } else {
                            overflow.clear();
                            overflow.extend_from_slice(&small);
                            overflow.push(pair);
                            use_overflow = true;
                        }
                    } else {
                        overflow.push(pair);
                    }
                }
                if use_overflow {
                    f(entry.id, &overflow)?;
                } else {
                    f(entry.id, &small[..n])?;
                }
            }
            Some(())
        };
        for node in self.nodes.values() {
            visit_node(node)?;
        }
        if let Some(tail) = &self.tail {
            visit_node(tail)?;
        }
        Some(())
    }

    /// Iterate field views only (for the memory estimate).
    pub fn values(&self) -> impl Iterator<Item = FieldsRef<'_>> {
        self.iter().map(|(_, fields)| fields)
    }

    /// Iterate the stream ids in ascending order.
    pub fn keys(&self) -> impl DoubleEndedIterator<Item = &(u64, u64)> {
        self.nodes
            .values()
            .chain(self.tail.iter())
            .flat_map(|node| node.entries.iter().map(|entry| &entry.id))
    }

    fn range_impl<const DIRECT_BOUNDS: bool, R: std::ops::RangeBounds<(u64, u64)>>(
        &self,
        bounds: R,
    ) -> impl DoubleEndedIterator<Item = (&(u64, u64), FieldsRef<'_>)> {
        let lower = match bounds.start_bound() {
            std::ops::Bound::Included(id) | std::ops::Bound::Excluded(id) => {
                let starts_in_tail = DIRECT_BOUNDS
                    && self
                        .tail
                        .as_ref()
                        .and_then(StreamNode::first_id)
                        .is_some_and(|tail_first| *id >= tail_first);
                if starts_in_tail {
                    // Completed-node keys are strictly below the active tail. Starting the B-tree
                    // range at the requested tail id therefore suppresses the prior last-node
                    // replay while leaving the chained tail and exact bound filter unchanged.
                    *id
                } else {
                    self.nodes
                        .range(..=*id)
                        .next_back()
                        .map_or(*id, |(key, _)| *key)
                }
            }
            std::ops::Bound::Unbounded => (0, 0),
        };
        let include_tail = !DIRECT_BOUNDS
            || match (
                bounds.end_bound(),
                self.tail.as_ref().and_then(StreamNode::first_id),
            ) {
                // Every active-tail id is at least `tail_first`; a completed-node upper bound can
                // therefore omit the tail before reverse traversal starts filtering entries.
                (std::ops::Bound::Included(end), Some(tail_first)) => *end >= tail_first,
                (std::ops::Bound::Excluded(end), Some(tail_first)) => *end > tail_first,
                _ => true,
            };
        self.nodes
            .range(lower..)
            .map(|(_, node)| node)
            .chain(self.tail.iter().filter(move |_| include_tail))
            .flat_map(move |node| {
                node.entries
                    .iter()
                    .map(move |entry| (&entry.id, self.span_slice(&entry.span)))
            })
            .filter(move |(id, _)| stream_id_in_bounds(&bounds, id))
    }

    /// Iterate `(&id, FieldsRef)` over a stream-id range; double-ended for
    /// XREVRANGE's `.rev()`.
    pub fn range<R: std::ops::RangeBounds<(u64, u64)>>(
        &self,
        bounds: R,
    ) -> impl DoubleEndedIterator<Item = (&(u64, u64), FieldsRef<'_>)> {
        self.range_impl::<true, R>(bounds)
    }

    /// Exact pre-direct-bounds range traversal for same-binary benchmark and parity proof.
    #[doc(hidden)]
    pub fn bench_range_completed_node_reference<R: std::ops::RangeBounds<(u64, u64)>>(
        &self,
        bounds: R,
    ) -> impl DoubleEndedIterator<Item = (&(u64, u64), FieldsRef<'_>)> {
        self.range_impl::<false, R>(bounds)
    }

    fn maybe_compact(&mut self) {
        if self.arena.len() > 64 && self.dead > self.arena.len() / 2 {
            self.compact();
        }
    }

    /// Rebuild the arena from the live spans (in id order), dropping dead bytes.
    fn compact(&mut self) {
        let mut new_arena = Vec::with_capacity(self.arena.len().saturating_sub(self.dead));
        for node in self.nodes.values_mut().chain(self.tail.iter_mut()) {
            for entry in &mut node.entries {
                let start = entry.span.off;
                let end = entry.span.off + entry.span.len as usize;
                let new_off = new_arena.len();
                new_arena.extend_from_slice(&self.arena[start..end]);
                entry.span.off = new_off;
            }
        }
        self.arena = new_arena;
        self.dead = 0;
    }
}

/// Frozen pre-`frankenredis-5tjc0` all-nodes-in-B-tree stream directory. This
/// type exists only so `xadd_append` can execute both layouts in one benchmark
/// binary; production code never contains or branches on the reference layout.
#[cfg(any(test, feature = "bench-reference"))]
#[derive(Clone, Debug, Default)]
#[doc(hidden)]
pub struct PackedStreamLogBTreeReference {
    arena: Vec<u8>,
    nodes: std::collections::BTreeMap<(u64, u64), StreamNode>,
    dict: FieldDict,
    dead: usize,
    len: usize,
}

#[cfg(any(test, feature = "bench-reference"))]
impl PackedStreamLogBTreeReference {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn span_slice(&self, span: &FieldSpan) -> FieldsRef<'_> {
        FieldsRef {
            buf: &self.arena[span.off..span.off + span.len as usize],
            dict: &self.dict,
            count: span.count,
        }
    }

    fn intern_field(&mut self, name: &[u8]) -> usize {
        self.dict
            .position(name)
            .unwrap_or_else(|| self.dict.push(name))
    }

    fn node_key_for(&self, id: (u64, u64)) -> Option<(u64, u64)> {
        self.nodes
            .range(..=id)
            .next_back()
            .and_then(|(key, node)| node.position(id).is_ok().then_some(*key))
    }

    fn insert_new_span(&mut self, id: (u64, u64), span: FieldSpan) {
        if self.nodes.is_empty() {
            self.nodes.insert(id, StreamNode::with_entry(id, span));
            self.len += 1;
            return;
        }

        if let Some(key) = self.nodes.range(..=id).next_back().map(|(key, _)| *key) {
            let node_len = self.nodes.get(&key).map_or(0, |node| node.entries.len());
            let node_last = self.nodes.get(&key).and_then(StreamNode::last_id);
            if node_last.is_some_and(|last_id| id > last_id) {
                if node_len >= PACKED_STREAM_NODE_MAX_ENTRIES {
                    self.nodes.insert(id, StreamNode::with_entry(id, span));
                } else if let Some(node) = self.nodes.get_mut(&key) {
                    node.entries.push(StreamNodeEntry { id, span });
                }
                self.len += 1;
                return;
            }

            let mut node = self.nodes.remove(&key).expect("node key came from B-tree");
            let position = node
                .position(id)
                .expect_err("new stream id was checked absent before insertion");
            node.entries.insert(position, StreamNodeEntry { id, span });
            self.reinsert_node_after_insert(node, position);
            self.len += 1;
            return;
        }

        let first_key = self
            .nodes
            .keys()
            .next()
            .copied()
            .expect("non-empty stream index has a first node");
        let mut node = self.nodes.remove(&first_key).expect("first key exists");
        node.entries.insert(0, StreamNodeEntry { id, span });
        self.reinsert_node_after_insert(node, 0);
        self.len += 1;
    }

    fn reinsert_node_after_insert(&mut self, mut node: StreamNode, inserted_pos: usize) {
        if node.entries.len() > PACKED_STREAM_NODE_MAX_ENTRIES {
            let split_at = if inserted_pos == node.entries.len() - 1 {
                PACKED_STREAM_NODE_MAX_ENTRIES
            } else {
                node.entries.len() / 2
            };
            let right_entries = node.entries.split_off(split_at);
            let right = StreamNode {
                entries: right_entries,
            };
            if let Some(left_key) = node.first_id() {
                self.nodes.insert(left_key, node);
            }
            let right_key = right
                .first_id()
                .expect("split right node contains at least one entry");
            self.nodes.insert(right_key, right);
        } else {
            let key = node
                .first_id()
                .expect("reinserted stream node contains at least one entry");
            self.nodes.insert(key, node);
        }
    }

    fn insert_span_fallback(&mut self, id: (u64, u64), span: FieldSpan) -> bool {
        if let Some(key) = self.node_key_for(id) {
            let old_len = {
                let node = self.nodes.get_mut(&key).expect("node key came from B-tree");
                let position = node.position(id).expect("node contains requested id");
                let old = std::mem::replace(&mut node.entries[position].span, span);
                old.len as usize
            };
            self.dead += old_len;
            self.maybe_compact();
            true
        } else {
            self.insert_new_span(id, span);
            false
        }
    }

    pub fn insert<F: AsRef<[u8]>, V: AsRef<[u8]>>(
        &mut self,
        id: (u64, u64),
        pairs: &[(F, V)],
    ) -> bool {
        let off = self.arena.len();
        for (field, value) in pairs {
            let index = self.intern_field(field.as_ref());
            write_varint(&mut self.arena, index);
            write_varint(&mut self.arena, value.as_ref().len());
            self.arena.extend_from_slice(value.as_ref());
        }
        let span = FieldSpan {
            off,
            len: u32::try_from(self.arena.len() - off).unwrap_or(u32::MAX),
            count: u32::try_from(pairs.len()).unwrap_or(u32::MAX),
        };
        if self.nodes.is_empty() {
            self.nodes.insert(id, StreamNode::with_entry(id, span));
            self.len += 1;
            return false;
        }

        let mut strictly_after_last = false;
        let appended_to_last = {
            let mut last_entry = self.nodes.last_entry().expect("stream index is non-empty");
            let node = last_entry.get_mut();
            let last_id = node
                .last_id()
                .expect("a stream index node contains at least one entry");
            if id > last_id {
                strictly_after_last = true;
                if node.entries.len() < PACKED_STREAM_NODE_MAX_ENTRIES {
                    node.entries.push(StreamNodeEntry { id, span });
                    true
                } else {
                    false
                }
            } else {
                false
            }
        };
        if appended_to_last {
            self.len += 1;
            return false;
        }
        if strictly_after_last {
            self.nodes.insert(id, StreamNode::with_entry(id, span));
            self.len += 1;
            return false;
        }

        self.insert_span_fallback(id, span)
    }

    pub fn remove(&mut self, id: (u64, u64)) -> bool {
        let Some(key) = self.node_key_for(id) else {
            return false;
        };
        let mut node = self.nodes.remove(&key).expect("node key came from B-tree");
        let position = node.position(id).expect("node contains requested id");
        let removed = node.entries.remove(position);
        self.len -= 1;
        self.dead += removed.span.len as usize;
        if let Some(new_key) = node.first_id() {
            self.nodes.insert(new_key, node);
        }
        self.maybe_compact();
        true
    }

    fn maybe_compact(&mut self) {
        if self.arena.len() > 64 && self.dead > self.arena.len() / 2 {
            let mut new_arena = Vec::with_capacity(self.arena.len().saturating_sub(self.dead));
            for node in self.nodes.values_mut() {
                for entry in &mut node.entries {
                    let start = entry.span.off;
                    let end = entry.span.off + entry.span.len as usize;
                    let new_off = new_arena.len();
                    new_arena.extend_from_slice(&self.arena[start..end]);
                    entry.span.off = new_off;
                }
            }
            self.arena = new_arena;
            self.dead = 0;
        }
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.len
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    #[must_use]
    pub fn first_id(&self) -> Option<(u64, u64)> {
        self.nodes.values().next().and_then(StreamNode::first_id)
    }

    #[must_use]
    pub fn last_id(&self) -> Option<(u64, u64)> {
        self.nodes
            .values()
            .next_back()
            .and_then(StreamNode::last_id)
    }

    #[must_use]
    #[allow(clippy::type_complexity)]
    pub fn contents(&self) -> Vec<((u64, u64), Vec<(Vec<u8>, Vec<u8>)>)> {
        self.nodes
            .values()
            .flat_map(|node| {
                node.entries
                    .iter()
                    .map(|entry| (entry.id, self.span_slice(&entry.span).to_pairs()))
            })
            .collect()
    }

    #[must_use]
    #[allow(clippy::type_complexity)]
    pub fn layout(&self) -> Vec<((u64, u64), Vec<(u64, u64)>)> {
        self.nodes
            .iter()
            .map(|(key, node)| (*key, node.entries.iter().map(|entry| entry.id).collect()))
            .collect()
    }

    #[must_use]
    pub fn range_ids<R: std::ops::RangeBounds<(u64, u64)>>(&self, bounds: R) -> Vec<(u64, u64)> {
        let lower = match bounds.start_bound() {
            std::ops::Bound::Included(id) | std::ops::Bound::Excluded(id) => self
                .nodes
                .range(..=*id)
                .next_back()
                .map_or(*id, |(key, _)| *key),
            std::ops::Bound::Unbounded => (0, 0),
        };
        self.nodes
            .range(lower..)
            .flat_map(|(_, node)| node.entries.iter().map(|entry| entry.id))
            .filter(|id| stream_id_in_bounds(&bounds, id))
            .collect()
    }
}

fn stream_id_in_bounds<R: std::ops::RangeBounds<(u64, u64)> + ?Sized>(
    bounds: &R,
    id: &(u64, u64),
) -> bool {
    let start_ok = match bounds.start_bound() {
        std::ops::Bound::Included(start) => id >= start,
        std::ops::Bound::Excluded(start) => id > start,
        std::ops::Bound::Unbounded => true,
    };
    let end_ok = match bounds.end_bound() {
        std::ops::Bound::Included(end) => id <= end,
        std::ops::Bound::Excluded(end) => id < end,
        std::ops::Bound::Unbounded => true,
    };
    start_ok && end_ok
}

// ───────────────────────── packed string MAP (for small hashes) ────────────

/// Packed field→value map for SMALL hashes: a sequence of
/// `[vint klen][k][vint vlen][v]` records in insertion order, one allocation
/// instead of an `IndexMap` (heap block + hash slot per field). Mirrors
/// `PackedStrSet`; insert of an existing field keeps its position and replaces
/// the value in place (matching `IndexMap::insert`), so HGETALL/HKEYS/HVALS
/// order is byte-for-byte unchanged. (frankenredis-9mh3o step 3)
#[derive(Clone, Debug, Default)]
pub struct PackedStrMap {
    buf: Vec<u8>,
    len: u32,
}

/// Byte offsets of one record located by field: `(record_start, value_enc_start,
/// value_start, value_end)` where `record_start` begins `[klen]`,
/// `value_enc_start` begins `[vlen]`, `value_start..value_end` is the raw value.
struct Located {
    record_start: usize,
    value_enc_start: usize,
    value_start: usize,
    value_end: usize,
}

#[allow(dead_code)]
impl PackedStrMap {
    #[must_use]
    pub fn new() -> Self {
        Self {
            buf: Vec::new(),
            len: 0,
        }
    }

    #[must_use]
    pub fn with_capacity(bytes: usize) -> Self {
        Self {
            buf: Vec::with_capacity(bytes),
            len: 0,
        }
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.len as usize
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    #[must_use]
    pub(crate) fn inner_heap_bytes(&self) -> usize {
        mimalloc_size_class(self.buf.capacity())
    }

    #[must_use]
    pub fn byte_len(&self) -> usize {
        self.buf.len()
    }

    fn locate(&self, field: &[u8]) -> Option<Located> {
        let mut pos = 0;
        while pos < self.buf.len() {
            let record_start = pos;
            let (klen, k_start) = read_varint(&self.buf, pos);
            let k_end = k_start + klen;
            let (vlen, v_start) = read_varint(&self.buf, k_end);
            let v_end = v_start + vlen;
            if self.buf[k_start..k_end] == *field {
                return Some(Located {
                    record_start,
                    value_enc_start: k_end,
                    value_start: v_start,
                    value_end: v_end,
                });
            }
            pos = v_end;
        }
        None
    }

    #[must_use]
    pub fn get(&self, field: &[u8]) -> Option<&[u8]> {
        self.locate(field)
            .map(|l| &self.buf[l.value_start..l.value_end])
    }

    #[must_use]
    pub fn contains_key(&self, field: &[u8]) -> bool {
        self.locate(field).is_some()
    }

    /// Insert/overwrite `field`→`value`. Returns the previous value if the field
    /// existed (its position is preserved, value replaced in place); `None` if
    /// newly added (appended). Matches `IndexMap::insert`.
    pub fn insert(&mut self, field: Vec<u8>, value: Vec<u8>) -> Option<Vec<u8>> {
        if let Some(l) = self.locate(&field) {
            let old = self.buf[l.value_start..l.value_end].to_vec();
            let mut encoded = Vec::with_capacity(value.len() + 2);
            write_varint(&mut encoded, value.len());
            encoded.extend_from_slice(&value);
            self.buf.splice(l.value_enc_start..l.value_end, encoded);
            Some(old)
        } else {
            write_varint(&mut self.buf, field.len());
            self.buf.extend_from_slice(&field);
            write_varint(&mut self.buf, value.len());
            self.buf.extend_from_slice(&value);
            self.len += 1;
            None
        }
    }

    /// (frankenredis-qxfmr) Append a guaranteed-NEW field/value to the end of the
    /// buffer WITHOUT the O(n) `locate` scan `insert` performs. Caller MUST
    /// guarantee the field is not already present — appending a duplicate would
    /// create two records for the same field. Byte-identical to `insert(field,
    /// value)` on a field that does not yet exist; used to bulk-build a fresh map
    /// from already-unique pairs in one O(n) pass instead of N×O(n) inserts.
    pub fn append(&mut self, field: &[u8], value: &[u8]) {
        write_varint(&mut self.buf, field.len());
        self.buf.extend_from_slice(field);
        write_varint(&mut self.buf, value.len());
        self.buf.extend_from_slice(value);
        self.len += 1;
    }

    /// Borrowed-field upsert for callers that only need "was this field new?"
    /// instead of the previous value. Existing-field updates preserve the record
    /// position exactly like `IndexMap::insert`, but avoid materializing the
    /// field key and old value.
    pub fn insert_borrowed(&mut self, field: &[u8], value: Vec<u8>) -> bool {
        self.insert_borrowed_slice(field, &value)
    }

    pub fn insert_borrowed_slice(&mut self, field: &[u8], value: &[u8]) -> bool {
        if let Some(l) = self.locate(field) {
            let (value_len_prefix, value_len_prefix_len) = encode_varint_array(value.len());
            let new_encoded_len = value_len_prefix_len + value.len();
            let old_encoded_len = l.value_end - l.value_enc_start;
            if new_encoded_len == old_encoded_len {
                let value_start = l.value_enc_start + value_len_prefix_len;
                self.buf[l.value_enc_start..value_start]
                    .copy_from_slice(&value_len_prefix[..value_len_prefix_len]);
                self.buf[value_start..l.value_end].copy_from_slice(value);
            } else if new_encoded_len > old_encoded_len {
                let grow = new_encoded_len - old_encoded_len;
                let old_buf_len = self.buf.len();
                self.buf.resize(old_buf_len + grow, 0);
                self.buf
                    .copy_within(l.value_end..old_buf_len, l.value_end + grow);
                let value_start = l.value_enc_start + value_len_prefix_len;
                self.buf[l.value_enc_start..value_start]
                    .copy_from_slice(&value_len_prefix[..value_len_prefix_len]);
                self.buf[value_start..l.value_enc_start + new_encoded_len].copy_from_slice(value);
            } else {
                let shrink = old_encoded_len - new_encoded_len;
                let old_buf_len = self.buf.len();
                let value_start = l.value_enc_start + value_len_prefix_len;
                self.buf[l.value_enc_start..value_start]
                    .copy_from_slice(&value_len_prefix[..value_len_prefix_len]);
                self.buf[value_start..l.value_enc_start + new_encoded_len].copy_from_slice(value);
                self.buf.copy_within(
                    l.value_end..old_buf_len,
                    l.value_enc_start + new_encoded_len,
                );
                self.buf.truncate(old_buf_len - shrink);
            }
            false
        } else {
            write_varint(&mut self.buf, field.len());
            self.buf.extend_from_slice(field);
            write_varint(&mut self.buf, value.len());
            self.buf.extend_from_slice(value);
            self.len += 1;
            true
        }
    }

    /// Remove `field`; returns its value if present. Survivors keep order.
    pub fn shift_remove(&mut self, field: &[u8]) -> Option<Vec<u8>> {
        let l = self.locate(field)?;
        let old = self.buf[l.value_start..l.value_end].to_vec();
        self.buf.drain(l.record_start..l.value_end);
        self.len -= 1;
        Some(old)
    }

    /// nth (field, value) in insertion order (powers HRANDFIELD index selection).
    #[must_use]
    pub fn get_index(&self, idx: usize) -> Option<(&[u8], &[u8])> {
        self.iter().nth(idx)
    }

    #[must_use]
    pub fn iter(&self) -> PackedStrMapIter<'_> {
        PackedStrMapIter {
            buf: &self.buf,
            pos: 0,
            remaining: self.len as usize,
            fixed_klen: PACKED_VARINT_MODE,
            fixed_vlen: PACKED_VARINT_MODE,
        }
    }
}

impl FromIterator<(Vec<u8>, Vec<u8>)> for PackedStrMap {
    fn from_iter<I: IntoIterator<Item = (Vec<u8>, Vec<u8>)>>(iter: I) -> Self {
        let mut m = Self::new();
        for (k, v) in iter {
            m.insert(k, v);
        }
        m
    }
}

/// Borrowing iterator over (field, value) pairs, in insertion order.
pub struct PackedStrMapIter<'a> {
    buf: &'a [u8],
    pos: usize,
    remaining: usize,
    fixed_klen: u8,
    fixed_vlen: u8,
}

impl<'a> Iterator for PackedStrMapIter<'a> {
    type Item = (&'a [u8], &'a [u8]);
    fn next(&mut self) -> Option<Self::Item> {
        if self.remaining == 0 {
            return None;
        }
        if self.fixed_klen != PACKED_VARINT_MODE && self.fixed_vlen != PACKED_VARINT_MODE {
            let fk = usize::from(self.fixed_klen);
            let fv = usize::from(self.fixed_vlen);
            let k_start = self.pos;
            let k_end = k_start + fk;
            let v_end = k_end + fv;
            self.pos = v_end;
            self.remaining -= 1;
            return Some((&self.buf[k_start..k_end], &self.buf[k_end..v_end]));
        }
        if self.pos >= self.buf.len() {
            return None;
        }
        let (klen, k_start) = read_varint(self.buf, self.pos);
        let k_end = k_start + klen;
        let (vlen, v_start) = read_varint(self.buf, k_end);
        let v_end = v_start + vlen;
        self.pos = v_end;
        self.remaining = self.remaining.saturating_sub(1);
        Some((&self.buf[k_start..k_end], &self.buf[v_start..v_end]))
    }

    #[inline]
    fn size_hint(&self) -> (usize, Option<usize>) {
        (self.remaining, Some(self.remaining))
    }
}

impl<'a> ExactSizeIterator for PackedStrMapIter<'a> {}

// ───────────────────────── packed string LIST (for small lists) ─────────────

/// Packed element list for SMALL lists: a sequence of `[vint len][elem]` records
/// in order, one allocation instead of a `VecDeque<Vec<u8>>` (heap block per
/// element). Front operations and random insert/remove shift the buffer (O(n)),
/// which is the right trade below the list-max-listpack threshold (n ≤ 128) and
/// MATCHES redis's listpack list node — redis's quicklist only avoids the shift
/// for LARGE lists by chaining listpack nodes, so a single packed buffer is the
/// correct small-list representation. (frankenredis-9mh3o step 4)
///
/// `allow(dead_code)`: the primitive + its VecDeque-equivalence proptest land
/// first; wiring it into `Value::List` is the follow-up (step 4b).
#[derive(Clone, Debug, Default)]
pub struct PackedList {
    buf: Vec<u8>,
    len: usize,
}

#[allow(dead_code)]
impl PackedList {
    #[must_use]
    pub fn new() -> Self {
        Self {
            buf: Vec::new(),
            len: 0,
        }
    }

    #[must_use]
    pub fn with_capacity(bytes: usize) -> Self {
        Self {
            buf: Vec::with_capacity(bytes),
            len: 0,
        }
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.len
    }

    #[must_use]
    #[expect(
        dead_code,
        reason = "packed-list public helper kept for follow-up wiring"
    )]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    #[must_use]
    #[expect(
        dead_code,
        reason = "packed-list public helper kept for follow-up wiring"
    )]
    pub fn byte_len(&self) -> usize {
        self.buf.len()
    }

    /// `(record_start, elem_start, elem_end)` of the `idx`-th element.
    fn bounds(&self, idx: usize) -> Option<(usize, usize, usize)> {
        if idx >= self.len {
            return None;
        }
        let mut pos = 0;
        for _ in 0..idx {
            let (elen, e_start) = read_varint(&self.buf, pos);
            pos = e_start + elen;
        }
        let record_start = pos;
        let (elen, e_start) = read_varint(&self.buf, pos);
        Some((record_start, e_start, e_start + elen))
    }

    fn encode(elem: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(elem.len() + 2);
        write_varint(&mut out, elem.len());
        out.extend_from_slice(elem);
        out
    }

    pub fn push_back(&mut self, elem: &[u8]) {
        write_varint(&mut self.buf, elem.len());
        self.buf.extend_from_slice(elem);
        self.len += 1;
    }

    fn push_front_impl<const DIRECT: bool>(&mut self, elem: &[u8]) {
        if DIRECT {
            let (prefix, prefix_len) = encode_varint_array(elem.len());
            let record_len = prefix_len + elem.len();
            let old_len = self.buf.len();
            self.buf.reserve(record_len);
            self.buf.resize(old_len + record_len, 0);
            self.buf.copy_within(0..old_len, record_len);
            self.buf[..prefix_len].copy_from_slice(&prefix[..prefix_len]);
            self.buf[prefix_len..record_len].copy_from_slice(elem);
        } else {
            let enc = Self::encode(elem);
            self.buf.splice(0..0, enc);
        }
        self.len += 1;
    }

    pub fn push_front(&mut self, elem: &[u8]) {
        self.push_front_impl::<true>(elem);
    }

    /// Exact pre-optimization prepend retained for same-binary LPUSH measurement.
    #[doc(hidden)]
    pub fn push_front_splice_bench(&mut self, elem: &[u8]) {
        self.push_front_impl::<false>(elem);
    }

    pub fn pop_front(&mut self) -> Option<Vec<u8>> {
        self.pop_front_with(|elem| elem.map(<[u8]>::to_vec))
    }

    pub fn pop_front_with<R>(&mut self, f: impl FnOnce(Option<&[u8]>) -> R) -> R {
        let Some((_rs, es, ee)) = self.bounds(0) else {
            return f(None);
        };
        let out = f(Some(&self.buf[es..ee]));
        self.buf.drain(0..ee);
        self.len -= 1;
        out
    }

    pub fn pop_back(&mut self) -> Option<Vec<u8>> {
        self.pop_back_with(|elem| elem.map(<[u8]>::to_vec))
    }

    pub fn pop_back_with<R>(&mut self, f: impl FnOnce(Option<&[u8]>) -> R) -> R {
        let Some(last_idx) = self.len.checked_sub(1) else {
            return f(None);
        };
        let Some((rs, es, ee)) = self.bounds(last_idx) else {
            return f(None);
        };
        debug_assert_eq!(ee, self.buf.len(), "last record must end the buffer");
        let out = f(Some(&self.buf[es..ee]));
        self.buf.truncate(rs);
        self.len -= 1;
        out
    }

    /// (cc_fr) Batch LPOP-count: collect the first `count.min(len)` element values in order, then
    /// drain the whole front span in ONE `buf.drain` shift. `pop_front` × count re-shifts the
    /// remaining buffer on every call, so popping `count` of `n` is O(count·n) (quadratic when
    /// count ~ n); this is O(n). Byte-identical values + residual buffer to `count` `pop_front`s.
    pub fn drain_front_n(&mut self, count: usize) -> Vec<Vec<u8>> {
        let n = count.min(self.len);
        let mut out = Vec::with_capacity(n);
        let mut pos = 0;
        for _ in 0..n {
            let (elen, e_start) = read_varint(&self.buf, pos);
            let e_end = e_start + elen;
            out.push(self.buf[e_start..e_end].to_vec());
            pos = e_end;
        }
        self.buf.drain(0..pos);
        self.len -= n;
        out
    }

    pub fn drain_front_n_with(
        &mut self,
        count: usize,
        mut on_elem: impl FnMut(&[u8]),
    ) -> (usize, u64) {
        let n = count.min(self.len);
        let mut pos = 0;
        let mut removed_lp_bytes = 0u64;
        for _ in 0..n {
            let (elen, e_start) = read_varint(&self.buf, pos);
            let e_end = e_start + elen;
            let slice = &self.buf[e_start..e_end];
            removed_lp_bytes += list_lp_entry_bytes(slice);
            on_elem(slice);
            pos = e_end;
        }
        self.buf.drain(0..pos);
        self.len -= n;
        (n, removed_lp_bytes)
    }

    /// (cc_fr) Batch RPOP-count: pop the last `count.min(len)` elements in POP ORDER (last element
    /// first, matching `pop_back` repeated). Scans ONCE to the split point, collects the tail, and
    /// `truncate`s — O(len). `pop_back` × count is O(count·len) because each `pop_back` re-scans from
    /// the front via `bounds(len-1)` (no backlen). Byte-identical values + residual to `count`
    /// `pop_back`s.
    pub fn drain_back_n(&mut self, count: usize) -> Vec<Vec<u8>> {
        let n = count.min(self.len);
        let keep = self.len - n;
        // Scan to the start of element `keep` (the first element to remove).
        let mut pos = 0;
        for _ in 0..keep {
            let (elen, e_start) = read_varint(&self.buf, pos);
            pos = e_start + elen;
        }
        let truncate_at = pos;
        // Collect the removed tail front-to-back, then reverse for pop_back order.
        let mut out = Vec::with_capacity(n);
        for _ in 0..n {
            let (elen, e_start) = read_varint(&self.buf, pos);
            let e_end = e_start + elen;
            out.push(self.buf[e_start..e_end].to_vec());
            pos = e_end;
        }
        self.buf.truncate(truncate_at);
        self.len -= n;
        out.reverse();
        out
    }

    pub fn drain_back_n_with(
        &mut self,
        count: usize,
        mut on_elem: impl FnMut(&[u8]),
    ) -> (usize, u64) {
        let n = count.min(self.len);
        let keep = self.len - n;
        let mut pos = 0;
        for _ in 0..keep {
            let (elen, e_start) = read_varint(&self.buf, pos);
            pos = e_start + elen;
        }
        let truncate_at = pos;
        let mut removed_lp_bytes = 0u64;
        if n <= 32 {
            let mut spans = [(0usize, 0usize); 32];
            for slot in spans.iter_mut().take(n) {
                let (elen, e_start) = read_varint(&self.buf, pos);
                let e_end = e_start + elen;
                *slot = (e_start, e_end);
                pos = e_end;
            }
            for &(e_start, e_end) in spans[..n].iter().rev() {
                let slice = &self.buf[e_start..e_end];
                removed_lp_bytes += list_lp_entry_bytes(slice);
                on_elem(slice);
            }
        } else {
            let mut spans = Vec::with_capacity(n);
            for _ in 0..n {
                let (elen, e_start) = read_varint(&self.buf, pos);
                let e_end = e_start + elen;
                spans.push((e_start, e_end));
                pos = e_end;
            }
            for &(e_start, e_end) in spans.iter().rev() {
                let slice = &self.buf[e_start..e_end];
                removed_lp_bytes += list_lp_entry_bytes(slice);
                on_elem(slice);
            }
        }
        self.buf.truncate(truncate_at);
        self.len -= n;
        (n, removed_lp_bytes)
    }

    #[must_use]
    pub fn get(&self, idx: usize) -> Option<&[u8]> {
        let (_rs, es, ee) = self.bounds(idx)?;
        Some(&self.buf[es..ee])
    }

    /// Replace the element at `idx` (LSET); returns false if out of range.
    pub fn set(&mut self, idx: usize, elem: &[u8]) -> bool {
        let Some((rs, _es, ee)) = self.bounds(idx) else {
            return false;
        };
        let (prefix, prefix_len) = encode_varint_array(elem.len());
        let record_len = prefix_len + elem.len();
        let old_record_len = ee - rs;
        if record_len == old_record_len {
            let elem_start = rs + prefix_len;
            self.buf[rs..elem_start].copy_from_slice(&prefix[..prefix_len]);
            self.buf[elem_start..ee].copy_from_slice(elem);
        } else if record_len > old_record_len {
            let grow = record_len - old_record_len;
            let old_len = self.buf.len();
            self.buf.reserve(grow);
            self.buf.resize(old_len + grow, 0);
            self.buf.copy_within(ee..old_len, ee + grow);
            let elem_start = rs + prefix_len;
            self.buf[rs..elem_start].copy_from_slice(&prefix[..prefix_len]);
            self.buf[elem_start..rs + record_len].copy_from_slice(elem);
        } else {
            let shrink = old_record_len - record_len;
            let old_len = self.buf.len();
            let elem_start = rs + prefix_len;
            self.buf[rs..elem_start].copy_from_slice(&prefix[..prefix_len]);
            self.buf[elem_start..rs + record_len].copy_from_slice(elem);
            self.buf.copy_within(ee..old_len, rs + record_len);
            self.buf.truncate(old_len - shrink);
        }
        true
    }

    /// Insert `elem` BEFORE index `idx` (`idx == len` appends), matching
    /// `VecDeque::insert`.
    pub fn insert(&mut self, idx: usize, elem: &[u8]) {
        if idx >= self.len {
            self.push_back(elem);
            return;
        }
        let (rs, _es, _ee) = self.bounds(idx).expect("idx < len");
        let (prefix, prefix_len) = encode_varint_array(elem.len());
        let record_len = prefix_len + elem.len();
        let old_len = self.buf.len();
        self.buf.reserve(record_len);
        self.buf.resize(old_len + record_len, 0);
        self.buf.copy_within(rs..old_len, rs + record_len);
        let elem_start = rs + prefix_len;
        self.buf[rs..elem_start].copy_from_slice(&prefix[..prefix_len]);
        self.buf[elem_start..rs + record_len].copy_from_slice(elem);
        self.len += 1;
    }

    pub fn remove(&mut self, idx: usize) -> Option<Vec<u8>> {
        let (rs, es, ee) = self.bounds(idx)?;
        let out = self.buf[es..ee].to_vec();
        self.buf.drain(rs..ee);
        self.len -= 1;
        Some(out)
    }

    pub fn retain(&mut self, mut keep: impl FnMut(&[u8]) -> bool) {
        let survivors: Vec<Vec<u8>> = self
            .iter()
            .filter(|e| keep(e))
            .map(<[u8]>::to_vec)
            .collect();
        let mut nb = PackedList::with_capacity(self.buf.len());
        for e in &survivors {
            nb.push_back(e);
        }
        *self = nb;
    }

    #[must_use]
    pub fn iter(&self) -> PackedListIter<'_> {
        PackedListIter {
            buf: &self.buf,
            pos: 0,
            remaining: self.len,
            fixed_elem_len: PACKED_VARINT_MODE,
        }
    }

    /// Iterator starting at element index `start`. A packed list is bounded by
    /// `PACKED_MAX_ENTRIES`, so the O(start) varint walk is trivially cheap.
    /// (frankenredis-3r9lz)
    pub fn iter_from(&self, start: usize) -> PackedListIter<'_> {
        let mut it = self.iter();
        for _ in 0..start {
            if it.next().is_none() {
                break;
            }
        }
        it
    }
}

impl<'a> FromIterator<&'a [u8]> for PackedList {
    fn from_iter<I: IntoIterator<Item = &'a [u8]>>(iter: I) -> Self {
        let mut l = PackedList::new();
        for e in iter {
            l.push_back(e);
        }
        l
    }
}

/// Borrowing iterator over packed list elements, front to back.
pub struct PackedListIter<'a> {
    buf: &'a [u8],
    pos: usize,
    remaining: usize,
    fixed_elem_len: u8,
}

impl<'a> Iterator for PackedListIter<'a> {
    type Item = &'a [u8];
    fn next(&mut self) -> Option<&'a [u8]> {
        if self.remaining == 0 {
            return None;
        }
        if self.fixed_elem_len != PACKED_VARINT_MODE {
            let flen = usize::from(self.fixed_elem_len);
            let start = self.pos;
            let end = start + flen;
            self.pos = end;
            self.remaining -= 1;
            return Some(&self.buf[start..end]);
        }
        if self.pos >= self.buf.len() {
            return None;
        }
        let (elen, e_start) = read_varint(self.buf, self.pos);
        let e_end = e_start + elen;
        self.pos = e_end;
        self.remaining = self.remaining.saturating_sub(1);
        Some(&self.buf[e_start..e_end])
    }

    #[inline]
    fn size_hint(&self) -> (usize, Option<usize>) {
        (self.remaining, Some(self.remaining))
    }
}

impl<'a> ExactSizeIterator for PackedListIter<'a> {}

use std::borrow::Cow;
use std::collections::VecDeque;
use std::sync::Arc;

use fr_persist::listpack::{
    ListpackValueSpan, RetainedListpackValueSpan, decode_retained_listpack_spans,
};

/// Storage for a list: a packed buffer while small, promoting to a chunked COW
/// deque (which keeps O(1) ends for large lists, redis's quicklist regime) past
/// the threshold. Drop-in for the former `VecDeque` — same front-to-back order
/// and identical push/pop/get/insert/remove/retain semantics, so
/// LRANGE/LINDEX/LPOP/etc. output is byte-for-byte unchanged.
/// (frankenredis-9mh3o step 4)
///
/// The large `Deque` payload is `Arc`-wrapped so that cloning a `ListValue`
/// (COPY, eviction sampling, any `Value::clone`) is an O(1) refcount bump
/// instead of a per-element heap clone of every `Vec<u8>` — redis pays a bulk
/// per-listpack-node memcpy at COPY time; we defer copying lazily to the first
/// mutation via `Arc::make_mut`. A uniquely-owned list (the normal push-built
/// path, refcount 1) make_mut's for free. A post-COPY write clones the outer
/// chunk directory and only the touched chunk (128 elements), not the whole
/// 50k-element list. (frankenredis-k8yfq / frankenredis-ng2b8.1)
#[derive(Clone, Debug)]
enum ListRepr {
    Packed(PackedList),
    Deque(Arc<ChunkedList>),
}

impl Default for ListRepr {
    fn default() -> Self {
        ListRepr::Packed(PackedList::new())
    }
}

/// Wraps the decoded list forms so a RETAINED (undecoded) RDB `QUICKLIST_2` record can
/// become a third case without every list method learning about it.
///
/// (BlackThrush 2026-08-27) Fourth arm of the retention lever, after zset `3f6e8c0b9`,
/// set `f8fa7dd6c` and hash `835d05854`. `frankenredis-qj6jn` already stopped this path
/// rebuilding elements -- it keeps the DECOMPRESSED node listpacks -- but the save then
/// re-encodes and re-COMPRESSES them, which is `lzf_compress` at 1,513,200 Ir/op, the
/// largest frame in the arm. The same half-measure the hash arm had.
///
/// The derived fields on `ListValue` (`lp_bytes`, `forced_quicklist`, `fill`,
/// `decided_by_write`) are computed EAGERLY at load, by the very same
/// `from_restored_quicklist2_nodes` the eager route uses, and only the chunks are
/// deferred. `frankenredis-c92f6` established that those totals may NOT be re-derived
/// from a payload by a second rule, so this lever does not try: it runs the one
/// implementation and keeps its answer.
#[derive(Clone, Debug)]
enum ListReprState {
    Ready(ListRepr),
    /// BOXED, for the reason the zset port measured: an enum is as wide as its widest
    /// variant, so an inline pending case would set the size of EVERY list in the
    /// keyspace.
    Pending(Box<PendingQuicklist2>),
}

/// A list loaded from an RDB `QUICKLIST_2` record and not yet read.
#[derive(Debug)]
struct PendingQuicklist2 {
    /// The RDB record BODY, verbatim: node count plus each node's container tag and
    /// its RDB-encoded string, exactly as they sat in the file. NOT the decompressed
    /// listpacks -- retaining those would leave the save calling `rdb_encode_string`,
    /// which IS the compressor.
    raw: Box<[u8]>,
    /// Element count, known without decoding. Answers `len()` from the header; the
    /// store asks a value its length while STORING it, and routing that through the
    /// materialiser has silently nullified this lever three times already.
    len: usize,
    decoded: std::cell::OnceCell<ListRepr>,
}

impl Clone for PendingQuicklist2 {
    fn clone(&self) -> Self {
        // A clone that has already materialised keeps the decoded form; one that has
        // not stays pending. Either way the raw bytes come along, so the clone can
        // still be saved verbatim.
        Self {
            raw: self.raw.clone(),
            len: self.len,
            decoded: self.decoded.clone(),
        }
    }
}

/// The four span operations the restored-node totals fold needs, so the ONE
/// implementation of that fold can run over either span type.
///
/// (BlackThrush 2026-08-27) `decode_value_spans` yields `ListpackValueSpan`;
/// `decode_retained_listpack_spans` converts those into the narrower
/// `RetainedListpackValueSpan` plus a side buffer of rendered integers. The RETAINING
/// load path wants the totals WITHOUT paying that conversion, and the eager path wants
/// them from the converted spans it already holds. `frankenredis-c92f6` refused
/// deriving these totals by a second rule, so the answer is one fold behind a trait --
/// not two folds that agree today.
trait ListNodeSpan {
    fn span_byte_len(&self) -> usize;
    fn span_is_string_encoded(&self) -> bool;
    fn span_first_byte(&self, listpack: &[u8], integer_bytes: &[u8]) -> Option<u8>;
    fn span_as_bytes<'a>(&'a self, listpack: &'a [u8], integer_bytes: &'a [u8]) -> &'a [u8];
}

impl ListNodeSpan for RetainedListpackValueSpan {
    #[inline]
    fn span_byte_len(&self) -> usize {
        self.byte_len()
    }
    #[inline]
    fn span_is_string_encoded(&self) -> bool {
        self.is_string_encoded()
    }
    #[inline]
    fn span_first_byte(&self, listpack: &[u8], integer_bytes: &[u8]) -> Option<u8> {
        self.first_byte(listpack, integer_bytes)
    }
    #[inline]
    fn span_as_bytes<'a>(&'a self, listpack: &'a [u8], integer_bytes: &'a [u8]) -> &'a [u8] {
        self.as_bytes(listpack, integer_bytes)
    }
}

impl ListNodeSpan for ListpackValueSpan {
    #[inline]
    fn span_byte_len(&self) -> usize {
        self.byte_len()
    }
    #[inline]
    fn span_is_string_encoded(&self) -> bool {
        self.is_string_encoded()
    }
    #[inline]
    fn span_first_byte(&self, listpack: &[u8], _integer_bytes: &[u8]) -> Option<u8> {
        // An integer span carries its rendering inline, so there is no side buffer.
        self.first_byte(listpack)
    }
    #[inline]
    fn span_as_bytes<'a>(&'a self, listpack: &'a [u8], _integer_bytes: &'a [u8]) -> &'a [u8] {
        // An integer span carries its rendering INLINE, so the result can borrow from
        // `self` as well as from the listpack -- which is why the trait takes `&'a self`.
        self.as_bytes(listpack)
    }
}

/// Raw and encoded totals for ONE packed node. THE implementation of the
/// `frankenredis-qj6jn` / `frankenredis-c92f6` rule; every caller goes through here.
///
/// `raw_total` is each element's own length. `enc_total` is DERIVED from the blob
/// length whenever fr would encode every entry the way this payload already has, and
/// falls back to the exact per-entry walk otherwise -- the derivation is invalid only
/// for a string span whose bytes are a canonical `i64`, which is why the first-byte
/// test is a pre-filter and `list_lp_int_scan_first` is the condition. The
/// `debug_assert` makes the walk the reference in every build with debug assertions,
/// so a payload that reaches the derivation and disagrees fails loudly.
fn packed_node_totals<S: ListNodeSpan>(
    bytes: &[u8],
    entries: &[S],
    integer_bytes: &[u8],
) -> (u64, u64) {
    let mut raw_total = 0_u64;
    let mut derivable = true;
    for span in entries {
        raw_total += span.span_byte_len() as u64;
        // Ordering is load-bearing: `span_as_bytes` materialises a bounds-checked
        // subslice, which is what `span_byte_len`/`span_first_byte` exist to avoid in
        // this fold, so the new term sits LAST and `&&` short-circuits. A
        // letter-leading list never reaches it and pays nothing.
        if derivable
            && span.span_is_string_encoded()
            && matches!(span.span_first_byte(bytes, integer_bytes), Some(b) if b.is_ascii_digit() || b == b'-')
            && list_lp_int_scan_first(span.span_as_bytes(bytes, integer_bytes)).is_some()
        {
            derivable = false;
        }
    }
    let enc_total = if derivable {
        bytes.len() as u64 - LIST_LP_OVERHEAD
    } else {
        entries
            .iter()
            .map(|span| list_lp_entry_bytes(span.span_as_bytes(bytes, integer_bytes)))
            .sum()
    };
    debug_assert_eq!(
        enc_total,
        entries
            .iter()
            .map(|span| list_lp_entry_bytes(span.span_as_bytes(bytes, integer_bytes)))
            .sum::<u64>(),
        "derived chunk total must equal the per-entry walk"
    );
    (raw_total, enc_total)
}

pub(crate) fn packed_node_totals_from_value_spans(
    bytes: &[u8],
    entries: &[ListpackValueSpan],
) -> (u64, u64) {
    packed_node_totals(bytes, entries, &[])
}

struct PackedNodeTotalsSink<'a> {
    bytes: &'a [u8],
    count: usize,
    raw_total: u64,
    derivable: bool,
}

impl fr_persist::listpack::ListpackSpanSink for PackedNodeTotalsSink<'_> {
    #[inline]
    fn push_string(
        &mut self,
        range: std::ops::Range<u32>,
    ) -> Result<(), fr_persist::listpack::ListpackError> {
        self.count += 1;
        let start = range.start as usize;
        let end = range.end as usize;
        self.raw_total += (end - start) as u64;
        if self.derivable
            && matches!(self.bytes.get(start), Some(&b) if b.is_ascii_digit() || b == b'-')
            && list_lp_int_scan_first(&self.bytes[start..end]).is_some()
        {
            self.derivable = false;
        }
        Ok(())
    }

    #[inline]
    fn push_integer(&mut self, value: i64) -> Result<(), fr_persist::listpack::ListpackError> {
        self.count += 1;
        self.raw_total += fr_persist::decimal_i64_len(value) as u64;
        Ok(())
    }

    #[inline]
    fn span_count(&self) -> usize {
        self.count
    }
}

pub(crate) fn packed_node_totals_from_listpack_orig(
    bytes: &[u8],
) -> Result<Option<(usize, u64, u64)>, fr_persist::listpack::ListpackError> {
    let entries = fr_persist::listpack::decode_value_spans(bytes)?;
    if entries.is_empty() {
        return Ok(None);
    }
    let (raw_total, enc_total) = packed_node_totals_from_value_spans(bytes, &entries);
    Ok(Some((entries.len(), raw_total, enc_total)))
}

/// (frankenredis-33832) Single-pass zero-allocation quicklist packed-node totals
/// computation directly over the listpack byte slice via [`fr_persist::listpack::ListpackSpanSink`].
///
/// Replaces `decode_value_spans(bytes)` + `packed_node_totals_from_value_spans(bytes, &entries)`
/// on `RDB_TYPE_LIST_QUICKLIST_2` (`RESTORE` and `DEBUG RELOAD` retained list load),
/// eliminating the per-node `Vec<ListpackValueSpan>` heap allocation, the 20-byte ASCII
/// decimal integer rendering loop, and the second pass over the span vector.
pub(crate) fn packed_node_totals_from_listpack(
    bytes: &[u8],
) -> Result<Option<(usize, u64, u64)>, fr_persist::listpack::ListpackError> {
    let sink = fr_persist::listpack::decode_spans_into(
        bytes,
        PackedNodeTotalsSink {
            bytes,
            count: 0,
            raw_total: 0,
            derivable: true,
        },
    )?;
    if sink.count == 0 {
        return Ok(None);
    }
    if sink.derivable {
        let enc_total = bytes.len() as u64 - LIST_LP_OVERHEAD;
        debug_assert_eq!(
            Some((sink.count, sink.raw_total, enc_total)),
            packed_node_totals_from_listpack_orig(bytes).ok().flatten(),
            "single-pass packed_node_totals_from_listpack must match orig"
        );
        Ok(Some((sink.count, sink.raw_total, enc_total)))
    } else {
        packed_node_totals_from_listpack_orig(bytes)
    }
}

const LIST_CHUNK_TARGET: usize = 128;
/// Minimum uncompressed listpack size (bytes) before Redis's quicklist attempts
/// LZF compression (`quicklist.c:82`).
const QUICKLIST_MIN_COMPRESS_BYTES: usize = 48;
/// Minimum byte savings required to keep an LZF-compressed quicklist node
/// (`quicklist.c:87`: compression is discarded when `lzf->sz + 8 >= node->sz`).
const QUICKLIST_MIN_COMPRESS_IMPROVE: usize = 8;

#[derive(Clone, Debug)]
struct DecodedListpackChunk {
    bytes: Vec<u8>,
    entries: Vec<RetainedListpackValueSpan>,
    integer_bytes: Vec<u8>,
}

fn decompress_lzf_listpack_chunk(
    compressed: &[u8],
    uncompressed_len: usize,
) -> DecodedListpackChunk {
    let bytes = fr_persist::lzf_decompress(compressed, uncompressed_len)
        .expect("internally LZF-compressed quicklist node must decompress");
    let spans = decode_retained_listpack_spans(&bytes)
        .expect("internally LZF-compressed quicklist node must decode as a valid listpack");
    let (entries, integer_bytes) = spans.into_parts();
    DecodedListpackChunk {
        bytes,
        entries,
        integer_bytes,
    }
}

#[derive(Clone, Debug)]
enum ListChunk {
    Owned {
        elems: Arc<Vec<Vec<u8>>>,
        /// Exact listpack byte length if known. `0` means a mutable path touched
        /// the chunk and the value must be recomputed before append/seal.
        lp_bytes: u64,
        /// True when physical order is reversed so repeated LPUSH can append at
        /// the Vec tail instead of shifting the whole front chunk.
        front_biased: bool,
    },
    Listpack {
        bytes: Arc<Vec<u8>>,
        entries: Arc<Vec<RetainedListpackValueSpan>>,
        integer_bytes: Arc<Vec<u8>>,
    },
    /// Interior quicklist node LZF-compressed per `list-compress-depth`
    /// (mirroring Redis `quicklist.c::__quicklistCompressNode`). The uncompressed
    /// listpack is dropped from memory; immutable reads lazily decode into
    /// `decoded`, and any subsequent mutation/recompression drops it again.
    CompressedLzf {
        compressed: Arc<Vec<u8>>,
        uncompressed_len: usize,
        entry_count: usize,
        decoded: Arc<std::sync::OnceLock<DecodedListpackChunk>>,
    },
}

impl ListChunk {
    fn from_vec(elems: Vec<Vec<u8>>) -> Self {
        let lp_bytes = owned_listpack_bytes(&elems);
        Self::Owned {
            elems: Arc::new(elems),
            lp_bytes,
            front_biased: false,
        }
    }

    /// (frankenredis-qj6jn) Reached only from the frozen `push_front_with_fill` reference;
    /// production builds the head chunk directly in `push_front_with_fill_sized`, which
    /// already holds the byte total this would recompute via `owned_listpack_bytes`.
    #[cfg(test)]
    fn from_front_vec(elems: Vec<Vec<u8>>) -> Self {
        let lp_bytes = owned_listpack_bytes(&elems);
        Self::Owned {
            elems: Arc::new(elems),
            lp_bytes,
            front_biased: true,
        }
    }

    fn from_listpack(
        bytes: Vec<u8>,
        entries: Vec<RetainedListpackValueSpan>,
        integer_bytes: Vec<u8>,
    ) -> Self {
        Self::Listpack {
            bytes: Arc::new(bytes),
            entries: Arc::new(entries),
            integer_bytes: Arc::new(integer_bytes),
        }
    }

    fn len(&self) -> usize {
        match self {
            Self::Owned { elems, .. } => elems.len(),
            Self::Listpack { entries, .. } => entries.len(),
            Self::CompressedLzf { entry_count, .. } => *entry_count,
        }
    }

    fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn get(&self, idx: usize) -> Option<&[u8]> {
        match self {
            Self::Owned {
                elems,
                front_biased,
                ..
            } => {
                if *front_biased {
                    elems
                        .get(elems.len().checked_sub(1 + idx)?)
                        .map(Vec::as_slice)
                } else {
                    elems.get(idx).map(Vec::as_slice)
                }
            }
            Self::Listpack {
                bytes,
                entries,
                integer_bytes,
            } => entries
                .get(idx)
                .map(|entry| entry.as_bytes(bytes, integer_bytes)),
            Self::CompressedLzf {
                compressed,
                uncompressed_len,
                decoded,
                ..
            } => {
                let d = decoded
                    .get_or_init(|| decompress_lzf_listpack_chunk(compressed, *uncompressed_len));
                d.entries
                    .get(idx)
                    .map(|entry| entry.as_bytes(&d.bytes, &d.integer_bytes))
            }
        }
    }

    /// Remove the LOGICAL FIRST element, keeping the chunk in reversed physical order so the
    /// removal is a `Vec::pop` rather than a `Vec::remove(0)`.
    ///
    /// (frankenredis-qj6jn) `pop_front` used to go through `make_mut`, which NORMALISES a chunk to
    /// forward order — it un-reverses a `front_biased` chunk on the way in — and then did
    /// `remove(0)`, shifting every remaining entry. Measured on a 400-element list of 15-byte
    /// elements, that shift was `__memcpy_avx_unaligned_erms` at 4,231.7 instructions per LPOP,
    /// 48 pct of the whole command, and it scaled with ENTRIES per chunk rather than bytes: at
    /// 60-byte elements, where a chunk holds about six times fewer entries, the same copy read
    /// 643.3.
    ///
    /// This is the exact mirror of `push_front_owned_impl`, which already reverses a chunk so a
    /// repeated LPUSH can `push` at the tail instead of `insert(0)`. The `front_biased` flag and
    /// every index that respects it already exist; this path stops throwing that away.
    ///
    /// The materialisation from `Listpack` collects REVERSED for the same reason — otherwise the
    /// first pop of a retained chunk would build forward and immediately reverse it.
    ///
    /// A chunk left front-biased makes a later `push_back` into it an `insert(0)`. That trade is
    /// not new: `push_front_owned_impl` has always left chunks biased the other way, and in a
    /// queue the head and tail are different chunks once a list spans more than one. The
    /// single-chunk alternating case is measured in this lever's ledger row.
    fn decompress_in_place(&mut self) {
        if let Self::CompressedLzf {
            compressed,
            uncompressed_len,
            decoded,
            ..
        } = self
        {
            let d = decoded
                .get_or_init(|| decompress_lzf_listpack_chunk(compressed, *uncompressed_len))
                .clone();
            *self = Self::from_listpack(d.bytes, d.entries, d.integer_bytes);
        }
    }

    fn try_compress_lzf(&mut self) -> bool {
        match self {
            Self::CompressedLzf { decoded, .. } => {
                if decoded.get().is_some() {
                    *decoded = Arc::new(std::sync::OnceLock::new());
                }
                return true;
            }
            Self::Owned {
                elems,
                front_biased,
                ..
            } => {
                if elems.is_empty() {
                    return false;
                }
                let slices: Vec<&[u8]> = if *front_biased {
                    elems.iter().rev().map(Vec::as_slice).collect()
                } else {
                    elems.iter().map(Vec::as_slice).collect()
                };
                if let Some(blob) = fr_persist::encode_listpack_strings_blob(&slices)
                    && let Ok(spans) = decode_retained_listpack_spans(&blob)
                {
                    let (entries, integer_bytes) = spans.into_parts();
                    *self = Self::from_listpack(blob, entries, integer_bytes);
                } else {
                    return false;
                }
            }
            Self::Listpack { .. } => {}
        }
        let Self::Listpack { bytes, entries, .. } = self else {
            return false;
        };
        if entries.is_empty() || bytes.len() < QUICKLIST_MIN_COMPRESS_BYTES {
            return false;
        }
        // Mirror quicklist.c:235: discard compression unless
        // `compressed.len() + MIN_COMPRESS_IMPROVE < node->sz`.
        let max_compressed = bytes
            .len()
            .saturating_sub(QUICKLIST_MIN_COMPRESS_IMPROVE + 1);
        if max_compressed == 0 {
            return false;
        }
        let Some(compressed) = fr_persist::lzf_compress(bytes, max_compressed) else {
            return false;
        };
        if compressed
            .len()
            .saturating_add(QUICKLIST_MIN_COMPRESS_IMPROVE)
            >= bytes.len()
        {
            return false;
        }
        *self = Self::CompressedLzf {
            compressed: Arc::new(compressed),
            uncompressed_len: bytes.len(),
            entry_count: entries.len(),
            decoded: Arc::new(std::sync::OnceLock::new()),
        };
        true
    }

    fn pop_front_owned(&mut self) -> Option<Vec<u8>> {
        self.decompress_in_place();
        if let Self::Listpack {
            bytes,
            entries,
            integer_bytes,
        } = self
        {
            let elems: Vec<Vec<u8>> = entries
                .iter()
                .rev()
                .map(|entry| entry.as_bytes(bytes, integer_bytes).to_vec())
                .collect();
            *self = Self::Owned {
                elems: Arc::new(elems),
                // The reversal permutes entries without changing their encoded
                // sizes, so the source listpack blob's length IS the exact
                // encoded length of the Owned chunk. A zero here made any later
                // DUMP trip the lp_bytes exactness assertion (and, in release,
                // bypass the node-size limit check). (frankenredis-rc-blocking-
                // wake-family: found by unit/type/list on the retained path)
                lp_bytes: bytes.len() as u64,
                front_biased: true,
            };
        }
        match self {
            Self::Owned {
                elems,
                lp_bytes,
                front_biased,
            } => {
                *lp_bytes = 0;
                let elems = Arc::make_mut(elems);
                if !*front_biased {
                    elems.reverse();
                    *front_biased = true;
                }
                elems.pop()
            }
            Self::Listpack { .. } | Self::CompressedLzf { .. } => {
                unreachable!("packed listpack node was materialized")
            }
        }
    }

    fn make_mut(&mut self) -> &mut Vec<Vec<u8>> {
        self.decompress_in_place();
        if let Self::Listpack {
            bytes,
            entries,
            integer_bytes,
        } = self
        {
            let elems = entries
                .iter()
                .map(|entry| entry.as_bytes(bytes, integer_bytes).to_vec())
                .collect();
            *self = Self::from_vec(elems);
        }
        match self {
            Self::Owned {
                elems,
                lp_bytes,
                front_biased,
            } => {
                *lp_bytes = 0;
                let elems = Arc::make_mut(elems);
                if *front_biased {
                    elems.reverse();
                    *front_biased = false;
                }
                elems
            }
            Self::Listpack { .. } | Self::CompressedLzf { .. } => {
                unreachable!("packed listpack node was materialized")
            }
        }
    }

    /// (frankenredis-99fwc) Seal a FULL `Owned` chunk into the compact
    /// `Listpack` representation — one packed blob instead of a `Vec<u8>` (24B
    /// header + a heap block) PER element. Called when a chunk becomes interior
    /// (a fresh chunk is started at the same end), so it is never appended to
    /// again; a later in-place mutation (`make_mut`) transparently re-materializes
    /// it. No-op for an already-`Listpack`/empty chunk or an over-budget encode.
    fn seal_if_owned(&mut self, fill: i64) {
        let Self::Owned {
            elems,
            lp_bytes,
            front_biased,
        } = self
        else {
            return;
        };
        if elems.is_empty() {
            return;
        }
        if *lp_bytes == 0 {
            *lp_bytes = owned_listpack_bytes(elems);
        }
        if list_node_exceeds_limit(fill, *lp_bytes, elems.len() as u64) {
            return;
        }
        let slices: Vec<&[u8]> = if *front_biased {
            elems.iter().rev().map(Vec::as_slice).collect()
        } else {
            elems.iter().map(Vec::as_slice).collect()
        };
        if let Some(blob) = fr_persist::encode_listpack_strings_blob(&slices)
            && let Ok(spans) = decode_retained_listpack_spans(&blob)
        {
            let (entries, integer_bytes) = spans.into_parts();
            *self = Self::from_listpack(blob, entries, integer_bytes);
        }
    }

    fn accepts_append(&mut self, elem: &[u8], fill: i64) -> bool {
        match self {
            Self::Owned {
                elems, lp_bytes, ..
            } => {
                if elems.is_empty() {
                    return true;
                }
                if *lp_bytes == 0 {
                    *lp_bytes = owned_listpack_bytes(elems);
                }
                quicklist_packed_node_accepts_local(elems.len(), *lp_bytes, elem.len(), fill)
            }
            Self::Listpack { bytes, entries, .. } => quicklist_packed_node_accepts_local(
                entries.len(),
                bytes.len() as u64,
                elem.len(),
                fill,
            ),
            Self::CompressedLzf {
                uncompressed_len,
                entry_count,
                ..
            } => quicklist_packed_node_accepts_local(
                *entry_count,
                *uncompressed_len as u64,
                elem.len(),
                fill,
            ),
        }
    }

    /// (frankenredis-qj6jn) Sized twin of [`Self::push_back_owned`] for a caller that has
    /// already computed this element's listpack length. `bulk_from_back`'s tail loop computes
    /// it for the ListValue's own `lp_bytes` and then this function recomputed the identical
    /// value for the CHUNK's -- measured at 78 calls per key per reload, 2,574.0 instr/key.
    fn push_back_owned_sized(&mut self, elem: Vec<u8>, added: EntryBytes) {
        debug_assert_eq!(added, EntryBytes::of(&elem));
        self.push_back_owned_impl(elem, added.get());
    }

    fn push_back_owned(&mut self, elem: Vec<u8>) {
        let added = list_lp_entry_bytes(&elem);
        self.push_back_owned_impl(elem, added);
    }

    fn push_back_owned_impl(&mut self, elem: Vec<u8>, added: u64) {
        self.decompress_in_place();
        if let Self::Listpack {
            bytes,
            entries,
            integer_bytes,
        } = self
        {
            let elems = entries
                .iter()
                .map(|entry| entry.as_bytes(bytes, integer_bytes).to_vec())
                .collect();
            *self = Self::from_vec(elems);
        }
        if let Self::Owned {
            elems,
            lp_bytes,
            front_biased,
        } = self
        {
            if *lp_bytes == 0 {
                *lp_bytes = owned_listpack_bytes(elems);
            }
            let elems = Arc::make_mut(elems);
            if *front_biased {
                elems.insert(0, elem);
            } else {
                elems.push(elem);
            }
            *lp_bytes += added;
        }
    }

    /// (frankenredis-qj6jn) Sized twin of [`Self::push_front_owned`], mirroring
    /// [`Self::push_back_owned_sized`]. `EntryBytes`'s only constructor calls
    /// `list_lp_entry_bytes`, so the caller cannot hand this a raw length by mistake.
    fn push_front_owned_sized(&mut self, elem: Vec<u8>, added: EntryBytes) {
        debug_assert_eq!(added, EntryBytes::of(&elem));
        self.push_front_owned_impl(elem, added.get());
    }

    /// (frankenredis-qj6jn) Reached only from the frozen `push_front_with_fill` reference;
    /// production goes through `push_front_owned_sized`.
    #[cfg(test)]
    fn push_front_owned(&mut self, elem: Vec<u8>) {
        let added = list_lp_entry_bytes(&elem);
        self.push_front_owned_impl(elem, added);
    }

    fn push_front_owned_impl(&mut self, elem: Vec<u8>, added: u64) {
        self.decompress_in_place();
        if let Self::Listpack {
            bytes,
            entries,
            integer_bytes,
        } = self
        {
            let elems = entries
                .iter()
                .map(|entry| entry.as_bytes(bytes, integer_bytes).to_vec())
                .collect();
            *self = Self::from_vec(elems);
        }
        if let Self::Owned {
            elems,
            lp_bytes,
            front_biased,
        } = self
        {
            if *lp_bytes == 0 {
                *lp_bytes = owned_listpack_bytes(elems);
            }
            let elems = Arc::make_mut(elems);
            if !*front_biased {
                elems.reverse();
                *front_biased = true;
            }
            elems.push(elem);
            *lp_bytes += added;
        }
    }

    fn iter(&self) -> ListChunkIter<'_> {
        match self {
            Self::Owned {
                elems,
                front_biased,
                ..
            } => {
                if *front_biased {
                    ListChunkIter::OwnedRev(elems.iter().rev())
                } else {
                    ListChunkIter::Owned(elems.iter())
                }
            }
            Self::Listpack {
                bytes,
                entries,
                integer_bytes,
            } => ListChunkIter::Listpack {
                bytes,
                integer_bytes,
                entries: entries.iter(),
            },
            Self::CompressedLzf {
                compressed,
                uncompressed_len,
                decoded,
                ..
            } => {
                let d = decoded
                    .get_or_init(|| decompress_lzf_listpack_chunk(compressed, *uncompressed_len));
                ListChunkIter::Listpack {
                    bytes: &d.bytes,
                    integer_bytes: &d.integer_bytes,
                    entries: d.entries.iter(),
                }
            }
        }
    }

    fn iter_from(&self, start: usize) -> ListChunkIter<'_> {
        match self {
            Self::Owned {
                elems,
                front_biased,
                ..
            } => {
                let start = start.min(elems.len());
                if *front_biased {
                    ListChunkIter::OwnedRev(elems[..elems.len() - start].iter().rev())
                } else {
                    ListChunkIter::Owned(elems[start..].iter())
                }
            }
            Self::Listpack {
                bytes,
                entries,
                integer_bytes,
            } => {
                let start = start.min(entries.len());
                ListChunkIter::Listpack {
                    bytes,
                    integer_bytes,
                    entries: entries[start..].iter(),
                }
            }
            Self::CompressedLzf {
                compressed,
                uncompressed_len,
                decoded,
                ..
            } => {
                let d = decoded
                    .get_or_init(|| decompress_lzf_listpack_chunk(compressed, *uncompressed_len));
                let start = start.min(d.entries.len());
                ListChunkIter::Listpack {
                    bytes: &d.bytes,
                    integer_bytes: &d.integer_bytes,
                    entries: d.entries[start..].iter(),
                }
            }
        }
    }

    fn iter_rev(&self) -> ListChunkRevIter<'_> {
        match self {
            Self::Owned {
                elems,
                front_biased,
                ..
            } => {
                if *front_biased {
                    ListChunkRevIter::Owned(elems.iter())
                } else {
                    ListChunkRevIter::OwnedRev(elems.iter().rev())
                }
            }
            Self::Listpack {
                bytes,
                entries,
                integer_bytes,
            } => ListChunkRevIter::Listpack {
                bytes,
                integer_bytes,
                entries: entries.iter().rev(),
            },
            Self::CompressedLzf {
                compressed,
                uncompressed_len,
                decoded,
                ..
            } => {
                let d = decoded
                    .get_or_init(|| decompress_lzf_listpack_chunk(compressed, *uncompressed_len));
                ListChunkRevIter::Listpack {
                    bytes: &d.bytes,
                    integer_bytes: &d.integer_bytes,
                    entries: d.entries.iter().rev(),
                }
            }
        }
    }
}

fn owned_listpack_bytes(elems: &[Vec<u8>]) -> u64 {
    LIST_LP_OVERHEAD
        + elems
            .iter()
            .map(|elem| list_lp_entry_bytes(elem))
            .sum::<u64>()
}

fn quicklist_packed_node_accepts_local(
    current_count: usize,
    current_bytes: u64,
    next_value_len: usize,
    fill: i64,
) -> bool {
    const QUICKLIST_SIZE_ESTIMATE_OVERHEAD: u64 = 8;
    let trial_bytes = current_bytes
        .saturating_add(next_value_len as u64)
        .saturating_add(QUICKLIST_SIZE_ESTIMATE_OVERHEAD);
    if fill >= 0 {
        if trial_bytes > LIST_SIZE_SAFETY_LIMIT {
            return false;
        }
        let count_limit = if fill == 0 { 1 } else { fill as usize };
        return current_count < count_limit;
    }
    trial_bytes <= list_neg_fill_size(fill)
}

#[derive(Clone, Debug, Default)]
struct ChunkedList {
    chunks: VecDeque<ListChunk>,
    len: usize,
    /// Number of leading elements in the listpack node that Redis preserves
    /// when an RPUSH command converts an existing listpack to quicklist.
    ///
    /// Redis decides that conversion from the pre-command listpack byte size
    /// plus the batch's raw value lengths, then appends the existing listpack
    /// as one node even when its precise encoded size is a few bytes over the
    /// configured node budget. The chunk layout is an internal implementation
    /// detail and may have split that logical node earlier, so DUMP/RDB
    /// synthesis must retain this command-history boundary explicitly.
    rpush_conversion_prefix_len: usize,
}

pub(crate) struct RetainedListpackChunk<'a> {
    pub(crate) bytes: &'a [u8],
    pub(crate) entries: &'a [RetainedListpackValueSpan],
    pub(crate) integer_bytes: &'a [u8],
}

pub(crate) enum QuicklistPackedNodePayload<'a> {
    Raw(Cow<'a, [u8]>),
    Lzf {
        compressed: Cow<'a, [u8]>,
        uncompressed_len: usize,
    },
}

pub(crate) struct QuicklistPackedNode<'a> {
    pub(crate) payload: QuicklistPackedNodePayload<'a>,
    pub(crate) uncompressed_len: usize,
}

impl ChunkedList {
    fn len(&self) -> usize {
        self.len
    }

    fn get(&self, idx: usize) -> Option<&[u8]> {
        let (chunk_idx, local_idx) = self.locate(idx)?;
        self.chunks.get(chunk_idx)?.get(local_idx)
    }

    fn locate(&self, idx: usize) -> Option<(usize, usize)> {
        if idx >= self.len {
            return None;
        }
        // (frankenredis-vizeb) Walk from whichever END is nearer, mirroring
        // redis quicklist's head/tail-relative node walk: front for the first
        // half, back for the second. A front-only scan made deep-tail access
        // (LINDEX/LSET key -1 on a long list) O(num_chunks); choosing the
        // nearer end makes it O(min(idx, len-1-idx) / chunk) — O(1) at either
        // end. Byte-identical: the chunks partition the list in order, so the
        // (chunk_idx, local_idx) returned is exactly the front-walk result.
        if idx < self.len / 2 {
            let mut base = 0usize;
            for (chunk_idx, chunk) in self.chunks.iter().enumerate() {
                let next = base + chunk.len();
                if idx < next {
                    return Some((chunk_idx, idx - base));
                }
                base = next;
            }
            None
        } else {
            // `base` tracks the index of the first element of the current chunk
            // as we sweep chunks from the back.
            let mut base = self.len;
            for (chunk_idx, chunk) in self.chunks.iter().enumerate().rev() {
                base -= chunk.len();
                if idx >= base {
                    return Some((chunk_idx, idx - base));
                }
            }
            None
        }
    }

    fn push_back(&mut self, elem: Vec<u8>) {
        self.push_back_with_fill(elem, -2);
    }

    /// (frankenredis-qj6jn) Sized twin of [`Self::push_back_with_fill`]: same control flow,
    /// but the element's listpack length is supplied instead of recomputed. A brand-new
    /// one-element chunk is built directly rather than through `ListChunk::from_vec`, whose
    /// `owned_listpack_bytes` would walk that single element to derive the number we already
    /// hold -- `LIST_LP_OVERHEAD + added` is that number by definition.
    fn push_back_with_fill_sized(&mut self, elem: Vec<u8>, fill: i64, added: EntryBytes) {
        debug_assert_eq!(added, EntryBytes::of(&elem));
        if let Some(back) = self.chunks.back_mut()
            && back.accepts_append(&elem, fill)
        {
            back.push_back_owned_sized(elem, added);
            self.len += 1;
            return;
        }
        if let Some(back) = self.chunks.back_mut() {
            back.seal_if_owned(fill);
        }
        self.chunks.push_back(ListChunk::Owned {
            elems: Arc::new(Vec::from([elem])),
            lp_bytes: LIST_LP_OVERHEAD + added.get(),
            front_biased: false,
        });
        self.len += 1;
    }

    fn push_back_with_fill(&mut self, elem: Vec<u8>, fill: i64) {
        if let Some(back) = self.chunks.back_mut()
            && back.accepts_append(&elem, fill)
        {
            back.push_back_owned(elem);
            self.len += 1;
            return;
        }
        // (frankenredis-99fwc) The back chunk is complete and about to become
        // interior. Seal it only if it already satisfies the same quicklist node
        // boundary that DUMP/DEBUG serialization will later require.
        if let Some(back) = self.chunks.back_mut() {
            back.seal_if_owned(fill);
        }
        self.chunks
            .push_back(ListChunk::from_vec(Vec::from([elem])));
        self.len += 1;
    }

    /// (frankenredis-qj6jn) Sized twin of [`Self::push_front_with_fill`], mirroring
    /// [`Self::push_back_with_fill_sized`]. `ListValue::push_front` has already computed this
    /// element's listpack length to fold into `lp_bytes`; without this twin the chunk computes
    /// it a SECOND time inside `push_front_owned`.
    ///
    /// THE ONE THING THAT IS NOT MECHANICAL ABOUT THE FRONT PAIR: the head insert invalidates
    /// `rpush_conversion_prefix_len`, which `quicklist_packed_nodes` reads to reproduce a
    /// historical node boundary, and that boundary IS the DUMP payload. The zeroing below is
    /// unconditional and independent of `added`, exactly as in the unsized form, so sizing
    /// cannot move it -- and `list_front_sized_matches_unsized_qj6jn` pins the node blobs
    /// across an RPUSH conversion rather than trusting that reading.
    fn push_front_with_fill_sized(&mut self, elem: Vec<u8>, fill: i64, added: EntryBytes) {
        debug_assert_eq!(added, EntryBytes::of(&elem));
        self.rpush_conversion_prefix_len = 0;
        if let Some(front) = self.chunks.front_mut()
            && front.accepts_append(&elem, fill)
        {
            front.push_front_owned_sized(elem, added);
            self.len += 1;
            return;
        }
        if let Some(front) = self.chunks.front_mut() {
            front.seal_if_owned(fill);
        }
        // `ListChunk::from_front_vec` would call `owned_listpack_bytes` over this one-element
        // Vec to recover a total we already hold; build the chunk directly instead, as
        // `push_back_with_fill_sized` does.
        self.chunks.push_front(ListChunk::Owned {
            elems: Arc::new(Vec::from([elem])),
            lp_bytes: LIST_LP_OVERHEAD + added.get(),
            front_biased: true,
        });
        self.len += 1;
    }

    /// (frankenredis-qj6jn) FROZEN REFERENCE, not production. Production routes through
    /// `push_front_with_fill_sized`; this is the pre-lever form kept so
    /// `list_front_sized_matches_unsized_qj6jn` has something independent to compare node
    /// blobs against. Do not "simplify" it to delegate to the sized twin -- that would make
    /// the test tautological, which `feedback_test_oracle_derived_from_source_is_tautological`
    /// is on record about. Delete it when the sized twin is deleted.
    #[cfg(test)]
    fn push_front_with_fill(&mut self, elem: Vec<u8>, fill: i64) {
        // A later head insertion can create or extend nodes before the
        // conversion prefix. Fall back to ordinary boundary synthesis rather
        // than retaining a stale leading-node claim.
        self.rpush_conversion_prefix_len = 0;
        if let Some(front) = self.chunks.front_mut()
            && front.accepts_append(&elem, fill)
        {
            front.push_front_owned(elem);
            self.len += 1;
            return;
        }
        if let Some(front) = self.chunks.front_mut() {
            front.seal_if_owned(fill);
        }
        self.chunks
            .push_front(ListChunk::from_front_vec(Vec::from([elem])));
        self.len += 1;
    }

    fn pop_front(&mut self) -> Option<Vec<u8>> {
        let out = self.chunks.front_mut()?.pop_front_owned()?;
        self.len -= 1;
        self.rpush_conversion_prefix_len = self
            .rpush_conversion_prefix_len
            .saturating_sub(1)
            .min(self.len);
        if self.chunks.front().is_some_and(ListChunk::is_empty) {
            self.chunks.pop_front();
        }
        Some(out)
    }

    fn pop_back(&mut self) -> Option<Vec<u8>> {
        let out = self.chunks.back_mut()?.make_mut().pop()?;
        self.len -= 1;
        self.rpush_conversion_prefix_len = self.rpush_conversion_prefix_len.min(self.len);
        if self.chunks.back().is_some_and(ListChunk::is_empty) {
            self.chunks.pop_back();
        }
        Some(out)
    }

    fn set(&mut self, idx: usize, elem: Vec<u8>) -> bool {
        let Some((chunk_idx, local_idx)) = self.locate(idx) else {
            return false;
        };
        let Some(chunk) = self.chunks.get_mut(chunk_idx) else {
            return false;
        };
        // (frankenredis-qj6jn) An in-place replacement does NOT move the node boundary: upstream
        // edits the listpack inside the existing quicklist node and the node COUNT is unchanged.
        // Measured at `list-max-listpack-size -1`, seed 250 (one retained node of 4,257 bytes):
        // LSET at index 0, at 249, and with a 200-byte value all left redis holding ONE node
        // (4,249 / 4,251 / 4,444), while fr cleared the claim and re-split into two. So the
        // prefix survives, and only its LENGTH could ever need adjusting -- which a replacement
        // never changes.
        chunk.make_mut()[local_idx] = elem;
        true
    }

    fn insert(&mut self, idx: usize, elem: Vec<u8>) {
        // (frankenredis-qj6jn) An APPEND lands AFTER the retained conversion prefix and cannot
        // disturb it, so it must NOT clear the claim. Upstream keeps the node the listpack
        // conversion produced and puts the appended element in a NEW node: measured at
        // `list-max-listpack-size -1`, seed 250 then LINSERT AFTER <last>, redis holds node 0 at
        // 4,257 bytes and grows node 1, while fr cleared the prefix and re-split at 4,087.
        // Elements matched; only the boundary moved -- and the boundary is the wire bytes.
        //
        // A non-append insert still invalidates: it can create or extend nodes INSIDE the
        // prefix, which is the same reason `push_front_with_fill` clears it.
        if idx >= self.len {
            self.push_back(elem);
            return;
        }
        self.rpush_conversion_prefix_len = 0;
        let Some((chunk_idx, local_idx)) = self.locate(idx) else {
            self.push_back(elem);
            return;
        };
        let chunk = &mut self.chunks[chunk_idx];
        chunk.make_mut().insert(local_idx, elem);
        self.len += 1;
        if chunk.len() > LIST_CHUNK_TARGET {
            let split_at = chunk.len() / 2;
            let right = chunk.make_mut().split_off(split_at);
            self.chunks
                .insert(chunk_idx + 1, ListChunk::from_vec(right));
        }
    }

    fn remove(&mut self, idx: usize) -> Option<Vec<u8>> {
        let (chunk_idx, local_idx) = self.locate(idx)?;
        // (frankenredis-qj6jn) A removal SHRINKS the retained node rather than destroying the
        // claim -- upstream deletes from the listpack inside the node and the node count is
        // unchanged. Measured: LREM of one middle element left redis with ONE node of 4,240
        // bytes where fr cleared and re-split. Decrement only when the removed index falls
        // INSIDE the prefix, exactly as `pop_front` already does for the head case.
        if idx < self.rpush_conversion_prefix_len {
            self.rpush_conversion_prefix_len -= 1;
        }
        let out = self.chunks[chunk_idx].make_mut().remove(local_idx);
        self.len -= 1;
        self.rpush_conversion_prefix_len = self.rpush_conversion_prefix_len.min(self.len);
        if self.chunks[chunk_idx].is_empty() {
            self.chunks.remove(chunk_idx);
        }
        Some(out)
    }

    fn retain(&mut self, mut keep: impl FnMut(&[u8]) -> bool) {
        self.rpush_conversion_prefix_len = 0;
        let mut next = ChunkedList::default();
        for elem in self.iter() {
            if keep(elem) {
                next.push_back(elem.to_vec());
            }
        }
        *self = next;
    }

    fn iter(&self) -> ChunkedListIter<'_> {
        ChunkedListIter {
            chunks: self.chunks.iter(),
            current: None,
        }
    }

    /// Back-to-front iterator. O(n) total (vs O(n*chunks) for repeated `get(i)`
    /// in a reverse scan). (frankenredis-gjyzr)
    fn iter_rev(&self) -> ChunkedListRevIter<'_> {
        ChunkedListRevIter {
            chunks: self.chunks.iter().rev(),
            current: None,
        }
    }

    /// Forward iterator starting at element index `start`, seeking at the CHUNK
    /// level from whichever end is closer — O(min(start, len-start)/chunk + chunk)
    /// instead of the O(start) element-by-element `iter().skip(start)`. Mirrors
    /// redis's quicklistIndex, which walks ~start/128 nodes from the nearest end.
    /// (frankenredis-3r9lz)
    fn iter_from(&self, start: usize) -> ChunkedListIter<'_> {
        if start >= self.len {
            return ChunkedListIter {
                chunks: self.chunks.range(self.chunks.len()..),
                current: None,
            };
        }
        let (chunk_idx, base) = if start * 2 <= self.len {
            let mut base = 0usize;
            let mut idx = 0usize;
            for chunk in self.chunks.iter() {
                let n = chunk.len();
                if start < base + n {
                    break;
                }
                base += n;
                idx += 1;
            }
            (idx, base)
        } else {
            let mut base = self.len;
            let mut idx = self.chunks.len();
            for chunk in self.chunks.iter().rev() {
                base -= chunk.len();
                idx -= 1;
                if start >= base {
                    break;
                }
            }
            (idx, base)
        };
        let local = start - base;
        let mut chunks = self.chunks.range(chunk_idx..);
        let current = chunks.next().map(|c| c.iter_from(local));
        ChunkedListIter { chunks, current }
    }
}

pub(crate) enum RestoredListNode {
    Plain(Vec<u8>),
    Listpack {
        bytes: Vec<u8>,
        entries: Vec<RetainedListpackValueSpan>,
        integer_bytes: Vec<u8>,
    },
}

fn flush_restore_plain_chunk(out: &mut ChunkedList, chunk: &mut Vec<Vec<u8>>) {
    if chunk.is_empty() {
        return;
    }
    let chunk = std::mem::take(chunk);
    out.len += chunk.len();
    out.chunks.push_back(ListChunk::from_vec(chunk));
}

impl ChunkedList {
    /// Build the chunk list from restored QUICKLIST_2 nodes and accumulate the
    /// growth-state totals in the SAME pass.
    ///
    /// Returns `(list, raw_total, enc_total)` where `raw_total` sums element
    /// lengths and `enc_total` sums `list_lp_entry_bytes` per element — exactly
    /// the fold `ListValue::rebuild_growth_state` performs, so the caller can
    /// skip that second full iteration over every element. Byte-identical: the
    /// same elements are summed, in the same encoding rules, and `+` is
    /// associative. Keeping the per-element `list_lp_entry_bytes` call (rather
    /// than deriving `enc_total` from the listpack header's `total_bytes`) is
    /// load-bearing: a non-canonically-encoded payload must keep yielding the
    /// same `lp_bytes` / `forced_quicklist` — and hence the same
    /// `OBJECT ENCODING` — as the re-walk did. (frankenredis-c92f6)
    fn from_restored_nodes(nodes: Vec<RestoredListNode>) -> (Self, u64, u64) {
        let mut out = ChunkedList::default();
        let mut plain_chunk = Vec::with_capacity(LIST_CHUNK_TARGET);
        let mut raw_total: u64 = 0;
        let mut enc_total: u64 = 0;
        for node in nodes {
            match node {
                RestoredListNode::Plain(elem) => {
                    raw_total += elem.len() as u64;
                    enc_total += list_lp_entry_bytes(&elem);
                    plain_chunk.push(elem);
                    if plain_chunk.len() == LIST_CHUNK_TARGET {
                        flush_restore_plain_chunk(&mut out, &mut plain_chunk);
                        plain_chunk = Vec::with_capacity(LIST_CHUNK_TARGET);
                    }
                }
                RestoredListNode::Listpack {
                    bytes,
                    entries,
                    integer_bytes,
                } => {
                    flush_restore_plain_chunk(&mut out, &mut plain_chunk);
                    // The decoded spans are still hot here; summing now avoids a
                    // second traversal of `bytes` through the chunk iterator.
                    //
                    // (frankenredis-qj6jn) `enc_total`'s share for this chunk is the BLOB LENGTH
                    // minus the listpack frame, whenever fr would encode every entry the way this
                    // payload already has. `dcd149230` established both halves of that:
                    //
                    //   * redis NEVER string-encodes a canonical decimal — 288 entries at every
                    //     integer width and both signs, plus the near-misses that must stay
                    //     strings, gave 0 — so the only way the two rules can differ is a
                    //     hand-crafted payload;
                    //   * fr picks the SAME integer widths as redis, pinned single-element at
                    //     every boundary including `i64::MIN`, 0 of 42 diverging.
                    //
                    // So an `Integer` span always agrees, and a `String` span disagrees only if
                    // its bytes are a canonical decimal — which requires a FIRST BYTE that is a
                    // digit or `-`. That is the same one-way implication `list_lp_entry_bytes`
                    // already relies on. One load and two compares per entry replace a classify
                    // and a fold that measured 192.00 instructions per element.
                    //
                    // `frankenredis-c92f6` refused deriving this total because a
                    // non-canonically-encoded payload must keep yielding the SAME `lp_bytes`,
                    // `forced_quicklist` and hence `OBJECT ENCODING` as the re-walk. That
                    // invariant is PRESERVED, not assumed: any chunk holding a digit-leading
                    // string falls back to the exact per-entry walk below.
                    //
                    // `raw_total` is unaffected — it needs each element's own length either way,
                    // so this shrinks the fold rather than removing it.
                    // (frankenredis-qj6jn) This loop needs each element's LENGTH and, for the
                    // guard, its FIRST BYTE. It used to get both from `span.as_bytes(&bytes)`,
                    // which materializes a bounds-checked subslice per entry to produce a slice
                    // whose only uses are `.len()` and `.first()`. A span already knows its own
                    // length, so `byte_len` and `first_byte` answer directly — and asking
                    // `is_string_encoded` rather than matching the variant here keeps the
                    // "nothing outside that module matches one" invariant its own comment relies
                    // on, which the previous form had quietly broken.
                    // ONE implementation of the c92f6/qj6jn rule, shared with the
                    // RETAINING path that computes these totals without building a
                    // chunk. Same fold, same derivation, same debug_assert reference.
                    let (node_raw, chunk_enc) =
                        packed_node_totals(&bytes, &entries, &integer_bytes);
                    raw_total += node_raw;
                    enc_total += chunk_enc;
                    out.len += entries.len();
                    out.chunks
                        .push_back(ListChunk::from_listpack(bytes, entries, integer_bytes));
                }
            }
        }
        flush_restore_plain_chunk(&mut out, &mut plain_chunk);
        (out, raw_total, enc_total)
    }
}

impl From<VecDeque<Vec<u8>>> for ChunkedList {
    fn from(d: VecDeque<Vec<u8>>) -> Self {
        let mut out = ChunkedList::default();
        let mut chunk = Vec::with_capacity(LIST_CHUNK_TARGET);
        for elem in d {
            chunk.push(elem);
            if chunk.len() == LIST_CHUNK_TARGET {
                out.len += chunk.len();
                out.chunks.push_back(ListChunk::from_vec(chunk));
                chunk = Vec::with_capacity(LIST_CHUNK_TARGET);
            }
        }
        if !chunk.is_empty() {
            out.len += chunk.len();
            out.chunks.push_back(ListChunk::from_vec(chunk));
        }
        out
    }
}

pub struct ChunkedListIter<'a> {
    chunks: std::collections::vec_deque::Iter<'a, ListChunk>,
    current: Option<ListChunkIter<'a>>,
}

impl<'a> Iterator for ChunkedListIter<'a> {
    type Item = &'a [u8];

    // (frankenredis-qj6jn) `#[inline]`: this forwarder is called ONCE PER ELEMENT by every
    // borrowed list read, and out of line it was its own callgrind frame. Profiled on
    // `LRANGE 0 -1` over a 300-element RESTORED list, the two layers cost 27.20 and 26.08
    // instructions per element -- 53 between them, against an `encode_bulk_string_slice` that
    // costs 58, for what is a match and a tail call. The layering is worth keeping (it is what
    // lets a retained listpack chunk hand out borrowed spans); the CALLS are not.
    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        loop {
            if let Some(current) = &mut self.current
                && let Some(elem) = current.next()
            {
                return Some(elem);
            }
            let chunk = self.chunks.next()?;
            self.current = Some(chunk.iter());
        }
    }
}

enum ListChunkIter<'a> {
    Owned(std::slice::Iter<'a, Vec<u8>>),
    OwnedRev(std::iter::Rev<std::slice::Iter<'a, Vec<u8>>>),
    Listpack {
        bytes: &'a [u8],
        integer_bytes: &'a [u8],
        entries: std::slice::Iter<'a, RetainedListpackValueSpan>,
    },
}

impl<'a> Iterator for ListChunkIter<'a> {
    type Item = &'a [u8];

    // (frankenredis-qj6jn) `#[inline]`: this forwarder is called ONCE PER ELEMENT by every
    // borrowed list read, and out of line it was its own callgrind frame. Profiled on
    // `LRANGE 0 -1` over a 300-element RESTORED list, the two layers cost 27.20 and 26.08
    // instructions per element -- 53 between them, against an `encode_bulk_string_slice` that
    // costs 58, for what is a match and a tail call. The layering is worth keeping (it is what
    // lets a retained listpack chunk hand out borrowed spans); the CALLS are not.
    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        match self {
            Self::Owned(iter) => iter.next().map(Vec::as_slice),
            Self::OwnedRev(iter) => iter.next().map(Vec::as_slice),
            Self::Listpack {
                bytes,
                integer_bytes,
                entries,
            } => entries
                .next()
                .map(|entry| entry.as_bytes(bytes, integer_bytes)),
        }
    }
}

/// Back-to-front borrowing iterator over a `ChunkedList` — chunks in reverse,
/// elements within each chunk in reverse. (frankenredis-gjyzr)
pub struct ChunkedListRevIter<'a> {
    chunks: std::iter::Rev<std::collections::vec_deque::Iter<'a, ListChunk>>,
    current: Option<ListChunkRevIter<'a>>,
}

impl<'a> Iterator for ChunkedListRevIter<'a> {
    type Item = &'a [u8];

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            if let Some(current) = &mut self.current
                && let Some(elem) = current.next()
            {
                return Some(elem);
            }
            let chunk = self.chunks.next()?;
            self.current = Some(chunk.iter_rev());
        }
    }
}

enum ListChunkRevIter<'a> {
    Owned(std::slice::Iter<'a, Vec<u8>>),
    OwnedRev(std::iter::Rev<std::slice::Iter<'a, Vec<u8>>>),
    Listpack {
        bytes: &'a [u8],
        integer_bytes: &'a [u8],
        entries: std::iter::Rev<std::slice::Iter<'a, RetainedListpackValueSpan>>,
    },
}

impl<'a> Iterator for ListChunkRevIter<'a> {
    type Item = &'a [u8];

    fn next(&mut self) -> Option<Self::Item> {
        match self {
            Self::Owned(iter) => iter.next().map(Vec::as_slice),
            Self::OwnedRev(iter) => iter.next().map(Vec::as_slice),
            Self::Listpack {
                bytes,
                integer_bytes,
                entries,
            } => entries
                .next()
                .map(|entry| entry.as_bytes(bytes, integer_bytes)),
        }
    }
}

// ── OBJECT ENCODING listpack/quicklist tracking (frankenredis-rc49s) ──
//
// Redis decides the listpack→quicklist transition at ADD time, not at query
// time: `listTypeTryConvertListpack` (t_list.c) converts when
// `quicklistNodeExceedsLimit(fill, lpBytes(existing) + sum(sdslen(added)),
// count)` — the newly-pushed elements are counted by their RAW byte length,
// while the existing listpack contributes its real encoded `lpBytes`. The
// result is therefore construction-order dependent and sticky, and CANNOT be
// reproduced by a stateless re-encode of the final contents (fr's old
// `list_fits_legacy_listpack_size` over-counted the last element by
// `encoded_len - raw_len`, flipping ~±1 element early/late at the 8 KiB
// boundary). We mirror the real semantics by tracking, incrementally, the
// exact `lpBytes` of the list and the sticky decision under the DEFAULT byte
// budget (`list-max-listpack-size = -2` ⇒ 8192; the only value for which
// `forced_quicklist` is consulted — other budgets fall back to the stateless
// estimate in `Store::object_encoding`).
const LIST_LP_OVERHEAD: u64 = 7; // 4-byte total-bytes + 2-byte count header + 0xFF EOF

#[cfg(feature = "perf-ab-tail-entry-bytes")]
#[inline]
fn tail_entry_bytes_carry_enabled_impl() -> bool {
    static ORIG: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    !*ORIG.get_or_init(|| match std::env::var("FR_PERF_AB_TAIL_ENTRY_BYTES_ORIG") {
        Ok(value) => value == "1",
        Err(_) => false,
    })
}

#[cfg(not(feature = "perf-ab-tail-entry-bytes"))]
#[inline(always)]
const fn tail_entry_bytes_carry_enabled_impl() -> bool {
    true
}

/// (frankenredis-qj6jn) Does the bulk head builder carry each chunk's byte total, or let
/// `ListChunk::from_vec` recompute it? Production: carries, compiled to a constant. Under
/// `perf-ab-chunk-bytes-carry` a control process sets `FR_PERF_AB_CHUNK_BYTES_CARRY_ORIG=1`.
/// The toggle is read ONCE PER KEY, not per element -- deliberately, because a toggle inside
/// a per-element hot path was measured to move its own control arm (`fdb578bac`).
#[cfg(feature = "perf-ab-chunk-bytes-carry")]
#[inline]
fn chunk_bytes_carry_enabled_impl() -> bool {
    static ORIG: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    !*ORIG.get_or_init(
        || match std::env::var("FR_PERF_AB_CHUNK_BYTES_CARRY_ORIG") {
            Ok(value) => value == "1",
            Err(_) => false,
        },
    )
}

#[cfg(not(feature = "perf-ab-chunk-bytes-carry"))]
#[inline(always)]
const fn chunk_bytes_carry_enabled_impl() -> bool {
    true
}

/// (frankenredis-qj6jn) Is the promoted-list node encoder allowed to use the length the
/// packing loop already computed? Production: always, compiled to a constant. Under
/// `perf-ab-list-node-capacity` a control process sets
/// `FR_PERF_AB_LIST_NODE_CAPACITY_ORIG=1` to restore the grow-from-empty buffer, so both
/// arms live in ONE ELF. Separate from the fr-persist toggle on purpose: that site is
/// already shipped and stays ON in both arms here, which is what isolates THIS change.
#[cfg(feature = "perf-ab-list-node-capacity")]
#[inline]
fn list_node_capacity_enabled() -> bool {
    static ORIG: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    !*ORIG.get_or_init(
        || match std::env::var("FR_PERF_AB_LIST_NODE_CAPACITY_ORIG") {
            Ok(value) => value == "1",
            Err(_) => false,
        },
    )
}

#[cfg(not(feature = "perf-ab-list-node-capacity"))]
#[inline(always)]
const fn list_node_capacity_enabled() -> bool {
    true
}
const LIST_DEFAULT_BUDGET: u64 = 8192; // quicklistNodeLimit(-2) sz_limit
/// quicklist.c `SIZE_SAFETY_LIMIT` — a packed node is never allowed to exceed
/// this even when `list-max-listpack-size` is a positive (count) limit.
const LIST_SIZE_SAFETY_LIMIT: u64 = 8192;

/// quicklist.c `quicklistNodeLimit` size budget for a negative `fill`
/// (`optimization_level[] = {4096, 8192, 16384, 32768, 65536}`, clamped).
const fn list_neg_fill_size(fill: i64) -> u64 {
    const LV: [u64; 5] = [4096, 8192, 16384, 32768, 65536];
    let mut off = ((-fill) as usize).saturating_sub(1);
    if off >= LV.len() {
        off = LV.len() - 1;
    }
    LV[off]
}

/// quicklist.c `quicklistNodeExceedsLimit(fill, new_sz, new_count)` — the exact
/// redis predicate for whether a single packed (listpack) node has outgrown the
/// `list-max-listpack-size` budget. Negative fill ⇒ size budget; non-negative
/// fill ⇒ count budget, but a packed node still may not exceed
/// `SIZE_SAFETY_LIMIT`.
const fn list_node_exceeds_limit(fill: i64, new_sz: u64, new_count: u64) -> bool {
    if fill < 0 {
        new_sz > list_neg_fill_size(fill)
    } else if new_sz > LIST_SIZE_SAFETY_LIMIT {
        true
    } else {
        // Upstream treats fill 0 as "one entry per node" (quicklistNodeLimit:
        // a count budget of 0 degrades to 1) — the tcl test
        // 'List invalid list-max-listpack-size config' asserts a single entry
        // stays listpack under fill 0. quicklist_packed_node_accepts_local
        // already applied this clamp; the limit check must agree.
        // (frankenredis-rc-blocking-wake-family)
        new_count > (if fill < 1 { 1 } else { fill }) as u64
    }
}

/// Decimal integer that round-trips to its canonical form — mirrors
/// `parse_listpack_integer` in `lib.rs` so listpack int-encoding decisions
/// (and thus byte sizing) match the byte-exact encoder.
/// (frankenredis-qj6jn) The decimal fold is OPEN-CODED rather than a `str` parse, and the reason
/// is a stack frame, not the parse.
///
/// `i64`'s `FromStr` is an out-of-line call returning through an outparam, so any function
/// containing it needs a frame — which is why `308db786f` had to push the integer half behind
/// `#[inline(never)]` to get that frame off the string path, and why doing so cost an all-integer
/// list 2.4 pct (measured; `bd84d97d2`). With the fold open-coded there is no call and no frame,
/// so BOTH halves inline and neither shape pays for the other's needs.
///
/// The accepted language is unchanged: leading-zero, `+`, `-0`, empty and out-of-range inputs are
/// all still refused, INCLUDING `-9223372036854775808`.
///
/// (frankenredis-qj6jn) SINGLE-PASS, ported from the twin. This rule is implemented TWICE in the
/// workspace — here and as `fr_persist::parse_listpack_integer` — and `ac77762d8` (cc_fr,
/// 2026-07-10) fused the fr-persist copy from two passes to one and measured **1.399x** on 2048
/// canonical decimals, A/B null-gated and byte-identical in acceptance. This copy kept the
/// two-pass shape: `list_lp_int_bytes_are_canonical` ran `all(is_ascii_digit)` over every byte and
/// THEN a second loop re-scanned to fold. `2a4617295` open-coded that second loop by hand without
/// reading the twin, reconstructing the very shape cc_fr had just deleted.
///
/// The fused form does both in one walk: the leading-zero and `-0` rejections need only the FIRST
/// digit, and the per-digit `is_ascii_digit` gate inside the fold replaces the separate `all(...)`
/// scan. Non-integers still reject on the first non-digit byte, so a `20260818T...`-shaped string
/// exits at the `T` exactly as before.
///
/// The accumulator runs NEGATIVE so `i64::MIN` fits: building the magnitude positively cannot
/// represent 2^63, which is why the previous form needed a `u64` and a post-hoc negate.
/// `list_lp_int_bytes_are_canonical` is now `#[cfg(test)]`: a test still pins its acceptance,
/// but it is no longer on any production path.
/// The SUCCESS-optimised schedule: one pass, digit test fused with the accumulate.
///
/// Right for a caller whose entries mostly ARE integers -- the DUMP/encode side, which is the
/// population `ac77762d8` measured at 1.399x.
#[inline]
fn list_lp_int(entry: &[u8]) -> Option<i64> {
    list_lp_int_impl::<false>(entry)
}

/// The FAILURE-optimised schedule: reject on the first non-digit BEFORE any arithmetic.
///
/// (frankenredis-qj6jn) Right for a caller whose entries mostly are NOT integers. The restore
/// guard is exactly that -- it exists to find digit-leading strings that are not canonical
/// decimals, so nearly every call it makes is destined to fail.
///
/// `e83407622` measured what using the wrong schedule there costs: on `20260818T%06d`, eight
/// leading digits followed by a `T`, the fused form performs eight multiplies, eight subtracts and
/// sixteen overflow checks before reaching the byte that rejects the entry, and the frame regressed
/// 22.6 pct. A scan that bails at the `T` having done no arithmetic is what the two-pass form used
/// to do for free.
///
/// ONE ACCEPTANCE DEFINITION, TWO SCHEDULES. The const generic exists so the two cannot drift:
/// there is a single body, and a caller picks only the ORDER in which it does the same work.
/// Keeping two hand-written copies is what this bead has already paid for twice --
/// `2a4617295` rebuilt a shape `ac77762d8` had deleted, and `ec6eacac7` had to port a pre-filter
/// back the other way.
#[inline]
fn list_lp_int_scan_first(entry: &[u8]) -> Option<i64> {
    list_lp_int_impl::<true>(entry)
}

/// Shared body. `SCAN_FIRST` selects the schedule; the accepted language is identical either way,
/// which is the property the twin test against `fr_persist::listpack_entry_encoded_len` pins.
#[inline]
fn list_lp_int_impl<const SCAN_FIRST: bool>(entry: &[u8]) -> Option<i64> {
    if entry.is_empty() || entry.len() >= 21 {
        return None;
    }
    let (neg, digits): (bool, &[u8]) = match entry.first() {
        Some(b'-') => (true, &entry[1..]),
        _ => (false, entry),
    };
    if digits.is_empty() {
        return None;
    }
    // Redundant leading zero ("007", "00") and "-0" are both decided by the FIRST digit: only
    // "0" itself may begin with '0', and never with a sign in front of it. This runs before either
    // schedule and is why `%015d` rejects at byte 2 under both.
    if digits[0] == b'0' && (digits.len() > 1 || neg) {
        return None;
    }
    if SCAN_FIRST && !digits.iter().all(u8::is_ascii_digit) {
        // No arithmetic has been performed. This is the whole point of the schedule.
        return None;
    }
    let mut acc: i64 = 0;
    for &b in digits {
        if !SCAN_FIRST && !b.is_ascii_digit() {
            return None;
        }
        acc = acc.checked_mul(10)?.checked_sub((b - b'0') as i64)?;
    }
    if neg { Some(acc) } else { acc.checked_neg() }
}

/// True iff `entry` is the canonical base-10 text of an integer: optional '-',
/// no '+', no redundant leading zero, and not "-0". Range is still enforced by
/// the parse in `list_lp_int`.
// (frankenredis-qj6jn) TEST-ONLY since `15b146e10` ported the single-pass fold: that removed
// this function's last production caller, and the only remaining one is the test at the
// bottom of this file that pins its acceptance directly. `#[cfg(test)]` rather than
// `#[allow(dead_code)]` because it IS dead in a release build, and the release build saying
// so is the correct signal -- the first build after the freeze reported exactly this.
#[cfg(test)]
fn list_lp_int_bytes_are_canonical(entry: &[u8]) -> bool {
    let digits = match entry.first() {
        Some(b'-') => &entry[1..],
        Some(_) => entry,
        None => return false,
    };
    if digits.is_empty() || !digits.iter().all(u8::is_ascii_digit) {
        return false;
    }
    if digits[0] == b'0' && digits.len() > 1 {
        return false;
    }
    if entry[0] == b'-' && digits == b"0" {
        return false;
    }
    true
}

/// Number of bytes `encode_listpack_backlen` emits for a `data_len`.
fn list_lp_backlen_bytes(data_len: u64) -> u64 {
    if data_len <= 127 {
        1
    } else if data_len < 16_383 {
        2
    } else if data_len < 2_097_151 {
        3
    } else if data_len < 268_435_455 {
        4
    } else {
        5
    }
}

/// Exact number of listpack bytes one element occupies (encoding header/int
/// width + payload + backlen) — mirrors `encode_listpack_entry` /
/// `encode_listpack_integer_entry` in `lib.rs`.
/// (frankenredis-qj6jn) A listpack entry length that PROVABLY came from
/// [`list_lp_entry_bytes`], because that is its only constructor.
///
/// The sized push twins add this value straight into a chunk's `lp_bytes`, and `lp_bytes`
/// feeds `accepts_append` -> chunk boundary -> one quicklist node per chunk -> DUMP payload.
/// So a wrong length here is not a performance bug, it is a WRONG ANSWER against the
/// incumbent, and in release the `debug_assert`s that used to be the only guard are compiled
/// out. Wrapping it makes `elem.len()`, a stale local, or the value for a different element
/// fail to COMPILE rather than fail silently on the wire. The value still travels as a bare
/// `u64`, so the levers this protects keep their saving.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct EntryBytes(u64);

impl EntryBytes {
    /// The ONLY way to make one.
    #[inline]
    fn of(elem: &[u8]) -> Self {
        Self(list_lp_entry_bytes(elem))
    }

    #[inline]
    const fn get(self) -> u64 {
        self.0
    }
}

/// Data-byte count for an element that is NOT integer-encoded: encoding header (1/2/5) plus the
/// payload. Split out so both `list_lp_entry_bytes` and its cold twin can name it.
#[inline]
fn list_lp_string_data_len(len: usize) -> u64 {
    let header = if len < 64 {
        1
    } else if len < 4096 {
        2
    } else {
        5
    };
    header + len as u64
}

/// The integer half of [`list_lp_entry_bytes`], VERBATIM, kept out of line.
///
/// (frankenredis-qj6jn) This USED to be `#[inline(never)]`, because `list_lp_int` ended in a `str`
/// parse and so forced a stack frame the string path was paying for. That split won 0.92-6.37 pct
/// on string lists and LOST 2.4 pct on all-integer ones — the cost of the extra call it added to
/// the integer path. With the fold open-coded there is no frame to hide from, so the hint is gone
/// and the compiler is free to inline this into the wrapper. The first-byte split above stays: it
/// is still exact, and it still keeps the canonicity scan off the string path.
#[inline]
fn list_lp_entry_data_len_maybe_int(elem: &[u8]) -> u64 {
    if let Some(v) = list_lp_int(elem) {
        if (0..=127).contains(&v) {
            1
        } else if (-4096..=4095).contains(&v) {
            2
        } else if i16::try_from(v).is_ok() {
            3
        } else if (-8_388_608..=8_388_607).contains(&v) {
            4
        } else if i32::try_from(v).is_ok() {
            5
        } else {
            9
        }
    } else {
        list_lp_string_data_len(elem.len())
    }
}

/// (frankenredis-qj6jn) Called ONCE PER ELEMENT from two hot folds — the RESTORE growth-total
/// fold in `from_restored_nodes` and the bulk push builders — and callgrind charged the fused
/// form 33.00 instr/elem SELF on the RESTORE shape, for what is on the string path a length
/// compare, a three-way header pick and a five-way backlen pick.
///
/// THE FIRST BYTE DECIDES IT, and the implication runs only one way, which is why this is exact
/// rather than a heuristic. `list_lp_int` accepts only the CANONICAL decimal form, so it starts
/// by requiring `digits[0].is_ascii_digit()` after an optional leading `-`. An element whose
/// first byte is neither a digit nor `-` therefore CANNOT be integer-encoded, and the string
/// branch below is the same answer the fused form computed — not an approximation of it. An
/// element that DOES start with a digit or `-` still runs the original code, unchanged, in
/// `list_lp_entry_data_len_maybe_int`.
///
/// A plain `#[inline]` on the fused form was measured FIRST and did NOTHING: `list_lp_entry_bytes`
/// stayed a separate frame at exactly 9,900 instr/key, 33.00/elem, byte for byte. The cost was
/// never the missing hint — it was the frame the integer parse forces on every caller.
#[inline]
fn list_lp_entry_bytes(elem: &[u8]) -> u64 {
    let data_len: u64 = match elem.first() {
        Some(&b) if b.is_ascii_digit() || b == b'-' => list_lp_entry_data_len_maybe_int(elem),
        _ => list_lp_string_data_len(elem.len()),
    };
    if data_len <= 127 {
        data_len + 1
    } else {
        data_len + list_lp_backlen_bytes(data_len)
    }
}

/// Full list state used when a list promotes past single-allocation `PackedSlab`
/// (quicklist/deque chunks, pending RDB quicklist2, non-default `fill != -2`,
/// sticky `forced_quicklist`, or `lp_bytes > u16::MAX`).
#[derive(Clone, Debug)]
struct ListValueFull {
    repr_state: ListReprState,
    /// Exact `lpBytes` of this list encoded as a single listpack.
    lp_bytes: u64,
    /// Sticky listpack→quicklist decision. Set by the ADD-time / LSET-time
    /// conversion check (`note_command_grow` / `note_lset_grow`) under whatever
    /// `list-max-listpack-size` was active then; cleared by the AUTO shrink
    /// hysteresis. Consulted directly for the default (-2) budget and, via
    /// `forced_for_fill`, for non-default budgets.
    forced_quicklist: bool,
    /// `list-max-listpack-size` under which `forced_quicklist` was last
    /// evaluated. The non-(-2) encoding report trusts the sticky flag only when
    /// this matches the current config (so construction/load defaults baked
    /// under -2 cannot pollute a non-default report); the next mutation under
    /// the current config re-evaluates it. (frankenredis-lsetql)
    fill: i64,
    /// Quicklist `list-compress-depth` latched when this list converted from
    /// listpack to quicklist (or was restored/loaded from RDB), clamped to
    /// `u16::MAX` (`COMPRESS_MAX = (1 << 16) - 1`, matching `quicklist.c:141`).
    compress_depth: u16,
    /// True once a grow-WRITE (`note_command_grow` / `note_lset_grow`) has
    /// evaluated `forced_quicklist` under a real `list-max-listpack-size`.
    decided_by_write: bool,
}

impl Default for ListValueFull {
    fn default() -> Self {
        ListValueFull {
            repr_state: ListReprState::Ready(ListRepr::default()),
            lp_bytes: LIST_LP_OVERHEAD,
            forced_quicklist: false,
            fill: -2,
            compress_depth: 0,
            decided_by_write: false,
        }
    }
}

#[allow(dead_code)]
impl ListValueFull {
    fn inner_heap_bytes(&self) -> usize {
        match &self.repr_state {
            ListReprState::Pending(p) => {
                let mut total = mimalloc_size_class(std::mem::size_of::<PendingQuicklist2>())
                    .saturating_add(mimalloc_size_class(p.raw.len()));
                if let Some(repr) = p.decoded.get() {
                    total = total.saturating_add(Self::repr_heap_bytes(repr));
                }
                total
            }
            ListReprState::Ready(repr) => Self::repr_heap_bytes(repr),
        }
    }

    fn repr_heap_bytes(repr: &ListRepr) -> usize {
        match repr {
            ListRepr::Packed(p) => mimalloc_size_class(p.buf.capacity()),
            ListRepr::Deque(d) => {
                let mut total = mimalloc_size_class(std::mem::size_of::<ChunkedList>() + 16)
                    .saturating_add(mimalloc_size_class(
                        d.chunks
                            .capacity()
                            .saturating_mul(std::mem::size_of::<ListChunk>()),
                    ));
                for chunk in &d.chunks {
                    match chunk {
                        ListChunk::Owned { elems, .. } => {
                            total = total
                                .saturating_add(mimalloc_size_class(
                                    std::mem::size_of::<Vec<Vec<u8>>>() + 16,
                                ))
                                .saturating_add(mimalloc_size_class(
                                    elems
                                        .capacity()
                                        .saturating_mul(std::mem::size_of::<Vec<u8>>()),
                                ));
                            for e in elems.iter() {
                                total = total.saturating_add(mimalloc_size_class(e.capacity()));
                            }
                        }
                        ListChunk::Listpack {
                            bytes,
                            entries,
                            integer_bytes,
                        } => {
                            total = total
                                .saturating_add(mimalloc_size_class(bytes.capacity()))
                                .saturating_add(mimalloc_size_class(
                                    entries.capacity().saturating_mul(std::mem::size_of::<
                                        RetainedListpackValueSpan,
                                    >(
                                    )),
                                ))
                                .saturating_add(mimalloc_size_class(integer_bytes.capacity()));
                        }
                        ListChunk::CompressedLzf {
                            compressed,
                            decoded,
                            ..
                        } => {
                            total =
                                total.saturating_add(mimalloc_size_class(compressed.capacity()));
                            if let Some(d) = decoded.get() {
                                total = total
                                    .saturating_add(mimalloc_size_class(d.bytes.capacity()))
                                    .saturating_add(mimalloc_size_class(
                                        d.entries.capacity().saturating_mul(std::mem::size_of::<
                                            RetainedListpackValueSpan,
                                        >(
                                        )),
                                    ))
                                    .saturating_add(mimalloc_size_class(
                                        d.integer_bytes.capacity(),
                                    ));
                            }
                        }
                    }
                }
                total
            }
        }
    }

    fn from_packed_slab(header: PackedHeader, data: &[u8]) -> Self {
        let mut p = PackedList::with_capacity(if header.arg0 != PACKED_VARINT_MODE {
            data.len() + usize::from(header.count)
        } else {
            data.len()
        });
        for elem in packed_list_iter(header, data) {
            p.push_back(elem);
        }
        Self {
            repr_state: ListReprState::Ready(ListRepr::Packed(p)),
            lp_bytes: u64::from(header.aux),
            forced_quicklist: false,
            fill: -2,
            compress_depth: 0,
            decided_by_write: (header.arg1 & 1) != 0,
        }
    }
}

/// Decode a retained `QUICKLIST_2` record body back into chunks.
///
/// The expects are sound HERE and only here: a `Pending` is built only from a record
/// the decoder validated and the eager builder already consumed once, so every node
/// re-decodes. Nothing else may build a `Pending`.
fn materialize_pending_quicklist2(raw: &[u8]) -> ListRepr {
    let nodes = fr_persist::decode_quicklist2_packed_body(raw)
        .expect("validated retained list must decode its record body");
    let mut restored = Vec::with_capacity(nodes.len());
    for blob in nodes {
        let spans = fr_persist::listpack::decode_retained_listpack_spans(&blob)
            .expect("validated retained list must decode its node listpack");
        if spans.is_empty() {
            continue;
        }
        let (entries, integer_bytes) = spans.into_parts();
        restored.push(RestoredListNode::Listpack {
            bytes: blob,
            entries,
            integer_bytes,
        });
    }
    ListValueFull::from_restored_quicklist2_nodes(restored).into_repr()
}

#[allow(dead_code)]
impl ListValueFull {
    /// Every READ of the decoded form goes through here -- the single place a retained
    /// record materialises.
    #[inline]
    fn repr(&self) -> &ListRepr {
        match &self.repr_state {
            ListReprState::Ready(repr) => repr,
            ListReprState::Pending(pending) => pending
                .decoded
                .get_or_init(|| materialize_pending_quicklist2(&pending.raw)),
        }
    }

    /// Every WRITE goes through here, and it collapses the representation for good.
    #[inline]
    fn repr_mut(&mut self) -> &mut ListRepr {
        if let ListReprState::Pending(pending) = &mut self.repr_state {
            let repr = pending
                .decoded
                .take()
                .unwrap_or_else(|| materialize_pending_quicklist2(&pending.raw));
            self.repr_state = ListReprState::Ready(repr);
        }
        match &mut self.repr_state {
            ListReprState::Ready(repr) => repr,
            ListReprState::Pending(_) => unreachable!("collapsed above"),
        }
    }

    /// Consume this value for its decoded representation. Used by the materialiser,
    /// which wants the chunks and already holds the derived totals.
    #[inline]
    fn into_repr(self) -> ListRepr {
        match self.repr_state {
            ListReprState::Ready(repr) => repr,
            ListReprState::Pending(pending) => pending
                .decoded
                .into_inner()
                .unwrap_or_else(|| materialize_pending_quicklist2(&pending.raw)),
        }
    }

    #[inline]
    fn set_repr(&mut self, repr: ListRepr) {
        self.repr_state = ListReprState::Ready(repr);
    }

    /// The retained RDB record body, when this list has not been read or written yet.
    ///
    /// `None` once anything has touched it: a read fills the `OnceCell` and a write
    /// collapses to `Ready`, and `repr()` / `repr_mut()` are the only doors to the
    /// elements. That is an OWNERSHIP guarantee, not a convention.
    #[must_use]
    pub fn retained_rdb_body(&self) -> Option<&[u8]> {
        match &self.repr_state {
            ListReprState::Pending(p) if p.decoded.get().is_none() => Some(&p.raw),
            _ => None,
        }
    }

    /// Build a RETAINED list straight from an all-PACKED record, without ever
    /// constructing its chunks.
    ///
    /// (frankenredis-d4fux) Supersedes the first cut of this build path, which took a
    /// `ListValue` the eager builder produced and threw its chunks away; this one
    /// never builds them. The derived totals still
    /// come from `packed_node_totals`, the ONE implementation of the c92f6/qj6jn rule,
    /// so the two routes cannot disagree -- and the span CONVERSION
    /// (`decode_retained_listpack_spans`, a second span vector plus a rendered-integer
    /// side buffer) is skipped too, because this fold reads `decode_value_spans`
    /// output directly.
    ///
    /// `nodes` is `(blob, spans)` per PACKED node, in record order. Returns `None` for
    /// an empty list, which the caller must reject as a corrupt payload exactly as the
    /// eager route does.
    ///
    /// CALLER CONTRACT: every node must be PACKED (a PLAIN node has no listpack and
    /// must take the eager route), and `raw` must be the record body those nodes were
    /// decoded from.
    #[must_use]
    pub(crate) fn retained_quicklist2_from_totals(
        raw_total: u64,
        enc_total: u64,
        len: usize,
        multi_node: bool,
        raw: Vec<u8>,
    ) -> Option<Self> {
        if len == 0 {
            return None;
        }
        Some(Self {
            repr_state: ListReprState::Pending(Box::new(PendingQuicklist2 {
                raw: raw.into_boxed_slice(),
                len,
                decoded: std::cell::OnceCell::new(),
            })),
            lp_bytes: LIST_LP_OVERHEAD + enc_total,
            forced_quicklist: multi_node || LIST_LP_OVERHEAD + raw_total > LIST_DEFAULT_BUDGET,
            fill: -2,
            compress_depth: 0,
            decided_by_write: multi_node,
        })
    }
}

#[allow(dead_code)]
impl ListValueFull {
    /// Add `elem`'s encoded size to the running `lpBytes`. The sticky
    /// listpack→quicklist decision is NOT made here — redis decides once per
    /// command over the batch's RAW total via `note_command_grow`, so that
    /// multi-element commands (`RPUSH k a b c …`) are not over-counted by the
    /// per-element encoded inflation of earlier batch members.
    fn add_entry_bytes(&mut self, elem: &[u8]) {
        self.lp_bytes += list_lp_entry_bytes(elem);
    }

    /// Empty-listpack `lpBytes` (header + EOF) — the `lpBytes(existing)` term a
    /// command on a fresh key starts from.
    #[must_use]
    pub const fn empty_listpack_bytes() -> u64 {
        LIST_LP_OVERHEAD
    }

    /// Apply redis's ADD-time listpack→quicklist conversion for ONE command:
    /// `listTypeTryConvertListpack` converts (stickily) when
    /// `lpBytes(list before the command) + Σ sdslen(added) > sz_limit` under the
    /// default `-2` budget. `lp_before_command` is the list's `lpBytes`
    /// snapshotted BEFORE the command's pushes; `raw_add` is the sum of the RAW
    /// byte lengths of the newly-added elements. (frankenredis-rc49s)
    /// (frankenredis-qj6jn) Adopt the CURRENT `list-max-listpack-size` BEFORE a batch is pushed.
    ///
    /// `note_command_grow` sets `self.fill` too, but it runs AFTER the push loop, so a
    /// multi-value command chunks its whole batch against whatever fill the value happened to
    /// carry — the default `-2` on a fresh key. Upstream pushes into a quicklist already
    /// configured with the server's current value, so adopting it up front is the faithful
    /// order, not merely a convenient one.
    ///
    /// Measured: `LPUSH k a b c ...` of 300 elements at `list-max-listpack-size 128` chunked
    /// against the 8 KiB default budget, and the resulting chunks were then refused by the DUMP
    /// path for exceeding the real budget, sending the list to the forward accumulator that
    /// reverses its node order.
    pub fn adopt_fill(&mut self, fill: i64) {
        self.fill = fill;
    }

    #[must_use]
    pub fn compress_depth(&self) -> u16 {
        self.compress_depth
    }

    fn latch_compress_depth(&mut self, depth: u32) {
        self.compress_depth = depth.min(u32::from(u16::MAX)) as u16;
    }

    fn decompress_all_chunks(&mut self) {
        if let ListRepr::Deque(list) = self.repr_mut() {
            let list = Arc::make_mut(list);
            for chunk in &mut list.chunks {
                chunk.decompress_in_place();
            }
        }
    }

    /// Enforce Redis `quicklist.c::__quicklistCompress` invariants for this list's
    /// latched `compress_depth`:
    /// - Head `depth` and tail `depth` chunks stay uncompressed (`Listpack`/`Owned`).
    /// - Interior chunks (`depth <= idx < n - depth`) are sealed and LZF-compressed
    ///   when at least 48 bytes and LZF saves at least 8 bytes (`quicklist.c:227-238`).
    /// - No-op when `compress_depth == 0`.
    pub fn enforce_compression(&mut self) {
        if self.compress_depth == 0 {
            return;
        }
        if !self.forced_quicklist {
            self.compress_depth = 0;
            self.decompress_all_chunks();
            return;
        }
        let fill = self.fill;
        let needs_rechunk = match self.repr() {
            ListRepr::Packed(_) => true,
            ListRepr::Deque(d) => {
                d.rpush_conversion_prefix_len > 0
                    || d.chunks.iter().any(|chunk| match chunk {
                        ListChunk::Owned {
                            elems, lp_bytes, ..
                        } => {
                            let bytes = if *lp_bytes == 0 {
                                owned_listpack_bytes(elems)
                            } else {
                                *lp_bytes
                            };
                            list_node_exceeds_limit(fill, bytes, elems.len() as u64)
                        }
                        ListChunk::Listpack { bytes, entries, .. } => {
                            list_node_exceeds_limit(fill, bytes.len() as u64, entries.len() as u64)
                        }
                        ListChunk::CompressedLzf {
                            uncompressed_len,
                            entry_count,
                            ..
                        } => list_node_exceeds_limit(
                            fill,
                            *uncompressed_len as u64,
                            *entry_count as u64,
                        ),
                    })
            }
        };
        if needs_rechunk {
            let prefix_len = match self.repr() {
                ListRepr::Deque(d) => d.rpush_conversion_prefix_len.min(self.len()),
                ListRepr::Packed(_) => 0,
            };
            let elems: Vec<Vec<u8>> = self.iter().map(<[u8]>::to_vec).collect();
            let mut chunked = ChunkedList::default();
            if prefix_len > 0 {
                let mut cur_elems: Vec<Vec<u8>> = Vec::new();
                let mut cur_bytes = LIST_LP_OVERHEAD;
                for (idx, elem) in elems.into_iter().enumerate() {
                    let added = list_lp_entry_bytes(&elem);
                    if idx >= prefix_len
                        && !cur_elems.is_empty()
                        && !quicklist_packed_node_accepts_local(
                            cur_elems.len(),
                            cur_bytes,
                            elem.len(),
                            fill,
                        )
                    {
                        chunked.len += cur_elems.len();
                        chunked.chunks.push_back(ListChunk::Owned {
                            elems: Arc::new(std::mem::take(&mut cur_elems)),
                            lp_bytes: cur_bytes,
                            front_biased: false,
                        });
                        cur_bytes = LIST_LP_OVERHEAD;
                    }
                    cur_bytes += added;
                    cur_elems.push(elem);
                }
                if !cur_elems.is_empty() {
                    chunked.len += cur_elems.len();
                    chunked.chunks.push_back(ListChunk::Owned {
                        elems: Arc::new(cur_elems),
                        lp_bytes: cur_bytes,
                        front_biased: false,
                    });
                }
            } else {
                for elem in elems {
                    let added = EntryBytes::of(&elem);
                    chunked.push_back_with_fill_sized(elem, fill, added);
                }
            }
            self.set_repr(ListRepr::Deque(Arc::new(chunked)));
        }
        let depth = usize::from(self.compress_depth);
        if let ListRepr::Deque(list) = self.repr_mut() {
            let list = Arc::make_mut(list);
            let n = list.chunks.len();
            for (idx, chunk) in list.chunks.iter_mut().enumerate() {
                let is_interior = n > depth.saturating_mul(2) && idx >= depth && idx < n - depth;
                if is_interior {
                    chunk.try_compress_lzf();
                } else {
                    chunk.decompress_in_place();
                }
            }
        }
    }

    pub fn note_command_grow(&mut self, lp_before_command: u64, raw_add: u64, fill: i64) {
        self.note_command_grow_with_compress(lp_before_command, raw_add, fill, 0);
    }

    pub fn note_command_grow_with_compress(
        &mut self,
        lp_before_command: u64,
        raw_add: u64,
        fill: i64,
        compress_depth: u32,
    ) {
        let was_forced = self.forced_quicklist;
        self.fill = fill;
        self.decided_by_write = true;
        // After an ADD command the post-mutation length equals redis's
        // `lpLength(before) + add_length`, so `self.len()` is the count redis
        // feeds `quicklistNodeExceedsLimit`.
        if !self.forced_quicklist
            && list_node_exceeds_limit(fill, lp_before_command + raw_add, self.len() as u64)
        {
            self.forced_quicklist = true;
        }
        if !was_forced && self.forced_quicklist {
            self.latch_compress_depth(compress_depth);
        }
        if self.compress_depth != 0 {
            self.enforce_compression();
        }
    }

    /// RPUSH-specific command-level conversion accounting.
    ///
    /// When a later RPUSH converts an existing listpack, Redis retains that
    /// complete pre-command listpack as the first quicklist node. Its precise
    /// encoded size can exceed the configured budget because the conversion
    /// probe uses raw batch bytes. Record the prefix length so persistence can
    /// reproduce that historical node instead of re-splitting all values.
    pub fn note_rpush_command_grow(
        &mut self,
        lp_before_command: u64,
        raw_add: u64,
        added_count: usize,
        fill: i64,
    ) {
        self.note_rpush_command_grow_with_compress(
            lp_before_command,
            raw_add,
            added_count,
            fill,
            0,
        );
    }

    pub fn note_rpush_command_grow_with_compress(
        &mut self,
        lp_before_command: u64,
        raw_add: u64,
        added_count: usize,
        fill: i64,
        compress_depth: u32,
    ) {
        let was_forced = self.forced_quicklist;
        self.fill = fill;
        self.decided_by_write = true;
        if !self.forced_quicklist
            && list_node_exceeds_limit(fill, lp_before_command + raw_add, self.len() as u64)
        {
            self.forced_quicklist = true;
        }
        if !was_forced && self.forced_quicklist {
            let prefix_len = self.len().saturating_sub(added_count);
            if prefix_len != 0
                && let ListRepr::Deque(list) = self.repr_mut()
            {
                Arc::make_mut(list).rpush_conversion_prefix_len = prefix_len;
            }
            self.latch_compress_depth(compress_depth);
            if self.compress_depth != 0 {
                self.enforce_compression();
            }
            return;
        }
        if self.compress_depth != 0 {
            self.enforce_compression();
        }

        // (frankenredis-qj6jn) THE OTHER HALF OF THE SAME RULE, and the one fr was missing.
        //
        // Upstream decides at COMMAND time on the RAW batch bytes. When that probe says the
        // batch fits, the object stays a listpack for the whole command and is converted
        // AFTERWARDS from the finished listpack — which yields exactly ONE quicklist node, even
        // though that node can exceed the budget. Only when the raw probe fires up front does
        // upstream convert first and then split by budget, which is the branch above.
        //
        // fr promotes its own representation on ENTRY COUNT (`PACKED_MAX_ENTRIES`), so a batch
        // in that window arrives here already a Deque and re-splits on ENCODED size. Measured
        // against vendored redis 7.2.4 at `list-max-listpack-size -1` with 15-byte elements:
        // n = 250/256/260 gave redis ONE node and fr TWO. The window is exactly where
        // `raw < budget < encoded`; below it neither splits, above it both do.
        if !self.forced_quicklist
            && let ListRepr::Deque(list) = self.repr_mut()
        {
            let whole = list.len();
            Arc::make_mut(list).rpush_conversion_prefix_len = whole;
        }
    }

    /// Apply redis's LSET-time conversion. `lsetCommand` runs
    /// `listTypeTryConversionAppend(o, value)` — `LIST_CONV_GROWING` over the
    /// CURRENT full listpack plus the new value's raw length, with
    /// `count = lpLength + 1` — BEFORE the index range check, so even an
    /// out-of-range LSET can stickily convert a full listpack to quicklist.
    /// (frankenredis-lsetql)
    pub fn note_lset_grow(&mut self, value_raw_len: u64, fill: i64) {
        self.note_lset_grow_with_compress(value_raw_len, fill, 0);
    }

    pub fn note_lset_grow_with_compress(
        &mut self,
        value_raw_len: u64,
        fill: i64,
        compress_depth: u32,
    ) {
        let was_forced = self.forced_quicklist;
        self.fill = fill;
        self.decided_by_write = true;
        if !self.forced_quicklist
            && list_node_exceeds_limit(fill, self.lp_bytes + value_raw_len, self.len() as u64 + 1)
        {
            self.forced_quicklist = true;
        }
        if !was_forced && self.forced_quicklist {
            self.latch_compress_depth(compress_depth);
        }
        if self.compress_depth != 0 {
            self.enforce_compression();
        }
    }

    /// LSET shrink accounting: the replaced value can SHRINK the node below
    /// the conversion boundary (an oversized/plain-sized entry replaced by a
    /// small one), which upstream lsetCommand converts back to listpack via
    /// listTypeTryConversion. Apply the same AUTO shrink hysteresis the pop
    /// paths apply. (frankenredis-rc-blocking-wake-family — unit/type/list
    /// 'List quicklist -> listpack encoding conversion' LSET arm)
    pub fn note_lset_shrink(&mut self) {
        self.shrink_hysteresis();
    }

    /// OBJECT ENCODING hint for a NON-default budget: `true` when the sticky
    /// listpack→quicklist decision was made under the current `fill`. A flag
    /// baked under a different budget (e.g. the -2 default a freshly-loaded list
    /// starts with) is NOT trusted here — the caller falls back to the stateless
    /// current-content check. (frankenredis-lsetql)
    #[must_use]
    pub fn forced_for_fill(&self, fill: i64) -> bool {
        self.forced_quicklist && self.fill == fill
    }

    /// Apply redis's AUTO shrink hysteresis: convert quicklist→listpack only
    /// once well below the limit, avoiding flapping. (t_list.c
    /// listTypeTryConvertQuicklist, LIST_CONV_AUTO)
    fn shrink_hysteresis(&mut self) {
        if self.is_empty() {
            self.lp_bytes = LIST_LP_OVERHEAD;
        }
        if !self.forced_quicklist {
            return;
        }
        // redis `listTypeTryConvertQuicklist` (LIST_CONV_SHRINKING): a quicklist
        // collapses back to a single listpack node only when that node both fits
        // the limit AND has fallen to at most HALF of it (hysteresis, so it does
        // not flap around the boundary). For the default -2 budget this reduces
        // to `lp_bytes <= 4096`, matching the prior `LIST_DEFAULT_REVERT` gate.
        let fill = self.fill;
        let count = self.len() as u64;
        if list_node_exceeds_limit(fill, self.lp_bytes, count) {
            if self.compress_depth != 0 {
                self.enforce_compression();
            }
            return;
        }
        let below_half = if fill < 0 {
            self.lp_bytes <= list_neg_fill_size(fill) / 2
        } else {
            count <= (fill as u64) / 2
        };
        if below_half {
            self.forced_quicklist = false;
            self.compress_depth = 0;
            self.decompress_all_chunks();
            if let ListRepr::Deque(list) = self.repr_mut() {
                Arc::make_mut(list).rpush_conversion_prefix_len = 0;
            }
        } else if self.compress_depth != 0 {
            self.enforce_compression();
        }
    }

    /// Account for a single element (with the given encoded size) leaving the
    /// listpack, in O(1).
    fn on_remove_one(&mut self, removed: &[u8]) {
        self.lp_bytes = self
            .lp_bytes
            .saturating_sub(list_lp_entry_bytes(removed))
            .max(LIST_LP_OVERHEAD);
        self.shrink_hysteresis();
    }

    /// Account for an arbitrary bulk removal (LREM/LTRIM) by recomputing
    /// `lp_bytes` from the survivors, then applying hysteresis.
    fn on_remove_bulk(&mut self) {
        self.lp_bytes = LIST_LP_OVERHEAD + self.iter().map(list_lp_entry_bytes).sum::<u64>();
        self.shrink_hysteresis();
    }

    /// Re-derive `lp_bytes` and `forced_quicklist` for a freshly-built list
    /// (load / RESTORE / internal bulk-build). The construction history is not
    /// available, so we treat the whole contents as a single bulk insertion:
    /// `forced` iff the total raw bytes would have exceeded the budget in one
    /// shot — the same test redis's bulk listpack→quicklist conversion applies.
    fn rebuild_growth_state(&mut self) {
        let (raw_total, enc_total): (u64, u64) = self.iter().fold((0, 0), |(r, e), elem| {
            (r + elem.len() as u64, e + list_lp_entry_bytes(elem))
        });
        self.lp_bytes = LIST_LP_OVERHEAD + enc_total;
        self.forced_quicklist = LIST_LP_OVERHEAD + raw_total > LIST_DEFAULT_BUDGET;
    }

    /// OBJECT ENCODING hint under the default byte budget: `true` when redis
    /// would report `quicklist`. Consulted only when `list_max_listpack_size`
    /// is the default `-2`. (frankenredis-rc49s)
    #[must_use]
    pub fn reports_quicklist_default(&self) -> bool {
        self.forced_quicklist
    }

    /// True when a grow-write has evaluated the sticky listpack→quicklist
    /// decision under a real `list-max-listpack-size` (vs a bulk-built list whose
    /// flag is only the stateless construction-time estimate). (frankenredis-a0p5p)
    #[must_use]
    pub fn encoding_decided_by_write(&self) -> bool {
        self.decided_by_write
    }

    /// The raw sticky listpack→quicklist flag (quicklist iff true), to be trusted
    /// only when `encoding_decided_by_write()`. (frankenredis-a0p5p)
    #[must_use]
    pub fn is_forced_quicklist(&self) -> bool {
        self.forced_quicklist
    }

    /// Exact `lpBytes` of this list as a single listpack (for tests/debug).
    #[must_use]
    pub fn listpack_byte_len(&self) -> u64 {
        self.lp_bytes
    }

    #[must_use]
    pub fn len(&self) -> usize {
        // Answered from the record's own count while the value is still retained.
        // Routing this through `repr()` materialises every RDB-loaded list the moment
        // the store asks how big it is -- and the store asks WHILE STORING IT. That
        // exact reader has silently nullified this lever three times (streams
        // 9e8536f11, zset 3f6e8c0b9, set f8fa7dd6c, the last of which landed EXACTLY
        // zero change until it was found).
        if let ListReprState::Pending(p) = &self.repr_state
            && p.decoded.get().is_none()
        {
            return p.len;
        }
        match self.repr() {
            ListRepr::Packed(p) => p.len(),
            ListRepr::Deque(d) => d.len(),
        }
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    #[must_use]
    pub fn get(&self, idx: usize) -> Option<&[u8]> {
        match self.repr() {
            ListRepr::Packed(p) => p.get(idx),
            ListRepr::Deque(d) => d.get(idx),
        }
    }

    fn promote(&mut self) {
        if let ListRepr::Packed(p) = self.repr() {
            let mut d: VecDeque<Vec<u8>> = VecDeque::with_capacity(p.len() + 1);
            for e in p.iter() {
                d.push_back(e.to_vec());
            }
            self.set_repr(ListRepr::Deque(Arc::new(ChunkedList::from(d))));
        }
    }

    /// (frankenredis-qj6jn) Build a list from a whole batch appended at the back, WITHOUT
    /// the packed intermediate the incremental path throws away.
    ///
    /// `Store::rpush_owned` on a fresh key does `ListValue::default()` then `push_back` per
    /// element. Because the value starts Packed, a batch larger than `PACKED_MAX_ENTRIES`
    /// writes its first 128 elements into a packed buffer, then `promote()` walks that buffer
    /// allocating a fresh `Vec<u8>` PER ELEMENT to get the bytes back out, builds a `VecDeque`
    /// and re-chunks it. On the RDB load path that happens on EVERY reload: measured at 12.95
    /// pct of a 200-entry list DEBUG RELOAD (`maybe_promote` inclusive).
    ///
    /// EQUIVALENCE IS BY CONSTRUCTION, and the construction is the argument. Starting empty
    /// and Packed, `push_back` at index `i` sees `p.len() == i`, so it promotes at the FIRST
    /// index where `i >= PACKED_MAX_ENTRIES || values[i].len() > PACKED_MAX_VALUE` — call it
    /// `i*`. `promote()` then builds `ChunkedList::from(VecDeque of values[..i*])`, and
    /// `values[i*..]` are appended by `push_back_with_fill`. This reproduces exactly that
    /// sequence: same `add_entry_bytes` order over all elements, the same `VecDeque` contents
    /// (moved rather than copied out of a packed buffer), the same `ChunkedList::from`, and
    /// the same tail appends. What it does NOT do is write the first `i*` elements into a
    /// buffer it is about to discard.
    ///
    /// Deliberately NOT `impl From<VecDeque<Vec<u8>>> for ListValue`: that chunks all N
    /// uniformly by `LIST_CHUNK_TARGET`, whereas the incremental path lets the first chunk
    /// keep growing under the `fill` budget. Those differ, and chunk boundaries are quicklist
    /// NODE boundaries in the DUMP, so substituting it would change bytes on the wire.
    /// `list_bulk_back_matches_incremental_push_qj6jn` pins this against the incremental path.
    ///
    /// Returns the built value and the raw byte total the caller needs for growth accounting.
    #[inline]
    fn chunk_bytes_carry_enabled() -> bool {
        chunk_bytes_carry_enabled_impl()
    }

    pub fn bulk_from_back(values: Vec<Vec<u8>>, fill: i64) -> (Self, u64) {
        let mut list = ListValueFull::default();
        // (frankenredis-qj6jn) Chunk against the CURRENT `list-max-listpack-size`. This used to
        // run at `ListValue::default()`'s `-2`, because `note_rpush_command_grow` adopts the
        // real fill only AFTER the batch is built — the same late-fill ordering `8c3376c09`
        // fixed for LPUSH. On the back path it was MASKED: the over-large chunks are refused by
        // `quicklist_packed_nodes` and the forward accumulator produces the right answer anyway,
        // so no parity row ever moved. What it cost was the accumulator walk.
        list.adopt_fill(fill);
        let mut raw_add = 0u64;

        // The count test is O(1) and it is the ONLY reason to look ahead at all. A batch that
        // cannot reach `PACKED_MAX_ENTRIES` may still promote on an over-long element, but the
        // ordinary loop already discovers that per element at no extra cost — so it runs with
        // NO pre-scan, and a small list pays nothing for this fast path existing. (Measured:
        // scanning unconditionally cost +0.41 pct at 40 elements, ~3x that arm's null, which
        // is a regression on the most common list size to buy a win on the rarest.)
        //
        // When the batch DOES exceed the count threshold, an over-long element beyond index
        // `PACKED_MAX_ENTRIES` cannot promote any earlier than the count does, so the look-ahead
        // is bounded at `PACKED_MAX_ENTRIES` regardless of how long the batch is.
        let promote_at = if values.len() > PACKED_MAX_ENTRIES {
            let head = &values[..PACKED_MAX_ENTRIES];
            Some(
                head.iter()
                    .position(|v| v.len() > PACKED_MAX_VALUE)
                    .unwrap_or(PACKED_MAX_ENTRIES),
            )
        } else {
            None
        };

        let Some(split) = promote_at else {
            // Never promotes: the packed path is what the incremental loop would do anyway.
            for v in values {
                raw_add += v.len() as u64;
                list.push_back(v);
            }
            return (list, raw_add);
        };

        let mut values = values;
        let tail = values.split_off(split);
        // (frankenredis-qj6jn) Chunk the head HERE, carrying each chunk's listpack byte total
        // as it is built, instead of handing a `VecDeque` to `ChunkedList::from` and letting
        // `ListChunk::from_vec` re-walk every element to recompute it.
        //
        // This loop already computes `list_lp_entry_bytes(v)` per element for `lp_bytes`, and
        // a chunk's `lp_bytes` is just `LIST_LP_OVERHEAD` plus those same per-element values.
        // Measured on the n=200 list reload, `from_vec` re-walked 138.67 elements per key per
        // reload for 4,576.0 instr/key -- entirely to recompute numbers this loop had in hand.
        // Same chunk boundaries (`LIST_CHUNK_TARGET`), same `lp_bytes`, same order, so the
        // built `ChunkedList` is identical; the debug assertion below pins that rather than
        // asserting it in prose.
        if !Self::chunk_bytes_carry_enabled() {
            // Control arm: hand the head to `ChunkedList::from`, which rebuilds every chunk's
            // byte total from scratch via `ListChunk::from_vec`.
            let head: VecDeque<Vec<u8>> = values
                .into_iter()
                .inspect(|v| raw_add += v.len() as u64)
                .inspect(|v| list.lp_bytes += list_lp_entry_bytes(v))
                .collect();
            list.set_repr(ListRepr::Deque(Arc::new(ChunkedList::from(head))));
            let fill = list.fill;
            for v in tail {
                raw_add += v.len() as u64;
                list.add_entry_bytes(&v);
                match list.repr_mut() {
                    ListRepr::Packed(p) => p.push_back(&v),
                    ListRepr::Deque(d) => Arc::make_mut(d).push_back_with_fill(v, fill),
                }
            }
            return (list, raw_add);
        }
        let mut chunked = ChunkedList::default();
        let mut chunk: Vec<Vec<u8>> = Vec::with_capacity(LIST_CHUNK_TARGET);
        let mut chunk_bytes = LIST_LP_OVERHEAD;
        for v in values {
            raw_add += v.len() as u64;
            let entry_bytes = list_lp_entry_bytes(&v);
            list.lp_bytes += entry_bytes;
            chunk_bytes += entry_bytes;
            chunk.push(v);
            if chunk.len() == LIST_CHUNK_TARGET {
                debug_assert_eq!(chunk_bytes, owned_listpack_bytes(&chunk));
                chunked.len += chunk.len();
                chunked.chunks.push_back(ListChunk::Owned {
                    elems: Arc::new(std::mem::replace(
                        &mut chunk,
                        Vec::with_capacity(LIST_CHUNK_TARGET),
                    )),
                    lp_bytes: chunk_bytes,
                    front_biased: false,
                });
                chunk_bytes = LIST_LP_OVERHEAD;
            }
        }
        if !chunk.is_empty() {
            debug_assert_eq!(chunk_bytes, owned_listpack_bytes(&chunk));
            chunked.len += chunk.len();
            chunked.chunks.push_back(ListChunk::Owned {
                elems: Arc::new(chunk),
                lp_bytes: chunk_bytes,
                front_biased: false,
            });
        }
        list.set_repr(ListRepr::Deque(Arc::new(chunked)));
        let fill = list.fill;
        // (frankenredis-qj6jn) Two loops rather than a per-element branch: the selector is read
        // ONCE PER KEY. A toggle inside a per-element loop was measured moving its own control
        // arm (`fdb578bac`), so the arms are kept whole instead.
        if Self::tail_entry_bytes_carry_enabled() {
            for v in tail {
                raw_add += v.len() as u64;
                let entry_bytes = EntryBytes::of(&v);
                list.lp_bytes += entry_bytes.get();
                match list.repr_mut() {
                    ListRepr::Packed(p) => p.push_back(&v),
                    ListRepr::Deque(d) => {
                        Arc::make_mut(d).push_back_with_fill_sized(v, fill, entry_bytes);
                    }
                }
            }
        } else {
            for v in tail {
                raw_add += v.len() as u64;
                list.add_entry_bytes(&v);
                match list.repr_mut() {
                    ListRepr::Packed(p) => p.push_back(&v),
                    ListRepr::Deque(d) => Arc::make_mut(d).push_back_with_fill(v, fill),
                }
            }
        }
        (list, raw_add)
    }

    /// (frankenredis-qj6jn) Does the tail loop hand the chunk the element length it just
    /// computed? Production: yes, compiled to a constant. Read once per key.
    #[inline]
    fn tail_entry_bytes_carry_enabled() -> bool {
        tail_entry_bytes_carry_enabled_impl()
    }

    fn maybe_promote(&mut self, added_len: usize) {
        if let ListRepr::Packed(p) = self.repr()
            && (p.len() >= PACKED_MAX_ENTRIES || added_len > PACKED_MAX_VALUE)
        {
            self.promote();
        }
    }

    /// (frankenredis-qj6jn) Compute this element's listpack length ONCE. `add_entry_bytes`
    /// computed it for the ListValue's total and `push_back_owned` then recomputed the
    /// identical value for the CHUNK's -- measured at 27.00 instructions per element, exactly,
    /// on two disjoint sizes of the loader's tail (`4c2ed3ecf`). This is the same redundancy on
    /// the LIVE RPUSH path.
    pub fn push_back(&mut self, elem: Vec<u8>) {
        let entry_bytes = EntryBytes::of(&elem);
        self.lp_bytes += entry_bytes.get();
        self.maybe_promote(elem.len());
        let fill = self.fill;
        match self.repr_mut() {
            ListRepr::Packed(p) => p.push_back(&elem),
            ListRepr::Deque(d) => {
                Arc::make_mut(d).push_back_with_fill_sized(elem, fill, entry_bytes);
            }
        }
    }

    pub fn push_front(&mut self, elem: Vec<u8>) {
        // (frankenredis-qj6jn) The accumulate sits AFTER `maybe_promote`, not before it as on
        // the back path. Neither `maybe_promote` nor `promote` reads `lp_bytes` -- they read
        // `repr` and the element LENGTH -- so the order is semantically free, and keeping the
        // value dead across the promote check is what stops the Packed arm, which never uses
        // it, from paying to carry it.
        self.maybe_promote(elem.len());
        let entry_bytes = EntryBytes::of(&elem);
        self.lp_bytes += entry_bytes.get();
        let fill = self.fill;
        match self.repr_mut() {
            ListRepr::Packed(p) => p.push_front(&elem),
            ListRepr::Deque(d) => {
                Arc::make_mut(d).push_front_with_fill_sized(elem, fill, entry_bytes);
            }
        }
    }

    /// (cc_fr) Borrowed siblings of [`Self::push_back`]/[`Self::push_front`]. The Packed repr
    /// (the common small-list case) copies STRAIGHT from the slice into its packed buffer, so
    /// LPUSH/RPUSH need not materialize an owned `Vec` per element — the old `push_*(bytes.to_vec())`
    /// alloc'd a temp Vec that was copied into the buffer then dropped. Only the Deque repr (large
    /// lists) needs an owned element (uncommon), where this `to_vec()`s exactly as before. Same
    /// `add_entry_bytes`/`maybe_promote`/repr dispatch ⇒ byte-identical to `push_*(elem.to_vec())`.
    pub fn push_back_borrowed(&mut self, elem: &[u8]) {
        let entry_bytes = EntryBytes::of(elem);
        self.lp_bytes += entry_bytes.get();
        self.maybe_promote(elem.len());
        let fill = self.fill;
        match self.repr_mut() {
            ListRepr::Packed(p) => p.push_back(elem),
            ListRepr::Deque(d) => {
                Arc::make_mut(d).push_back_with_fill_sized(elem.to_vec(), fill, entry_bytes);
            }
        }
    }

    fn push_front_borrowed_impl<const DIRECT: bool>(&mut self, elem: &[u8]) {
        self.maybe_promote(elem.len());
        let entry_bytes = EntryBytes::of(elem);
        self.lp_bytes += entry_bytes.get();
        let fill = self.fill;
        match self.repr_mut() {
            ListRepr::Packed(p) if DIRECT => p.push_front(elem),
            ListRepr::Packed(p) => p.push_front_splice_bench(elem),
            ListRepr::Deque(d) => {
                Arc::make_mut(d).push_front_with_fill_sized(elem.to_vec(), fill, entry_bytes);
            }
        }
    }

    pub fn push_front_borrowed(&mut self, elem: &[u8]) {
        self.push_front_borrowed_impl::<true>(elem);
    }

    /// Exact splice-prepend reference for the same-binary packed LPUSH A/B.
    #[doc(hidden)]
    pub fn push_front_borrowed_splice_bench(&mut self, elem: &[u8]) {
        self.push_front_borrowed_impl::<false>(elem);
    }

    /// (frankenredis-qj6jn) FROZEN REFERENCE for `list_front_sized_matches_unsized_qj6jn`:
    /// the exact pre-lever `push_front`, recomputing the entry length inside the chunk.
    #[cfg(test)]
    fn push_front_reference_qj6jn(&mut self, elem: Vec<u8>) {
        self.add_entry_bytes(&elem);
        self.maybe_promote(elem.len());
        let fill = self.fill;
        match self.repr_mut() {
            ListRepr::Packed(p) => p.push_front(&elem),
            ListRepr::Deque(d) => Arc::make_mut(d).push_front_with_fill(elem, fill),
        }
    }

    pub fn pop_front(&mut self) -> Option<Vec<u8>> {
        let removed = match self.repr_mut() {
            ListRepr::Packed(p) => p.pop_front(),
            ListRepr::Deque(d) => Arc::make_mut(d).pop_front(),
        };
        if let Some(ref r) = removed {
            self.on_remove_one(r);
        }
        removed
    }

    pub fn pop_front_with<R>(&mut self, f: impl FnOnce(Option<&[u8]>) -> R) -> R {
        let mut entry_bytes_opt = None;
        let out = match self.repr_mut() {
            ListRepr::Packed(p) => p.pop_front_with(|elem| {
                if let Some(bytes) = elem {
                    entry_bytes_opt = Some(list_lp_entry_bytes(bytes));
                }
                f(elem)
            }),
            ListRepr::Deque(d) => {
                let removed = Arc::make_mut(d).pop_front();
                if let Some(ref bytes) = removed {
                    entry_bytes_opt = Some(list_lp_entry_bytes(bytes));
                }
                f(removed.as_deref())
            }
        };
        if let Some(entry_bytes) = entry_bytes_opt {
            self.lp_bytes = self
                .lp_bytes
                .saturating_sub(entry_bytes)
                .max(LIST_LP_OVERHEAD);
            self.shrink_hysteresis();
        }
        out
    }

    pub fn pop_back(&mut self) -> Option<Vec<u8>> {
        let removed = match self.repr_mut() {
            ListRepr::Packed(p) => p.pop_back(),
            ListRepr::Deque(d) => Arc::make_mut(d).pop_back(),
        };
        if let Some(ref r) = removed {
            self.on_remove_one(r);
        }
        removed
    }

    pub fn pop_back_with<R>(&mut self, f: impl FnOnce(Option<&[u8]>) -> R) -> R {
        let mut entry_bytes_opt = None;
        let out = match self.repr_mut() {
            ListRepr::Packed(p) => p.pop_back_with(|elem| {
                if let Some(bytes) = elem {
                    entry_bytes_opt = Some(list_lp_entry_bytes(bytes));
                }
                f(elem)
            }),
            ListRepr::Deque(d) => {
                let removed = Arc::make_mut(d).pop_back();
                if let Some(ref bytes) = removed {
                    entry_bytes_opt = Some(list_lp_entry_bytes(bytes));
                }
                f(removed.as_deref())
            }
        };
        if let Some(entry_bytes) = entry_bytes_opt {
            self.lp_bytes = self
                .lp_bytes
                .saturating_sub(entry_bytes)
                .max(LIST_LP_OVERHEAD);
            self.shrink_hysteresis();
        }
        out
    }

    /// (cc_fr) Batch [`Self::pop_front`] of up to `count` elements (LPOP count), returned in pop
    /// order (front first). On the Packed repr this is ONE `drain_front_n` shift instead of `count`
    /// per-element `buf.drain`s (`pop_front` × count is O(count·n) — quadratic); the Deque repr,
    /// already O(1)/element, keeps the exact per-`pop_front` sequence. Byte-identical observable
    /// state (contents, len, lp_bytes, encoding) to calling `pop_front` `count` times: on Packed,
    /// `shrink_hysteresis` is a no-op (a listpack is never `forced_quicklist`) apart from the
    /// empty→`lp_bytes = OVERHEAD` reset, which the per-element `on_remove_one` calls reproduce.
    pub fn pop_front_n(&mut self, count: usize) -> Vec<Vec<u8>> {
        let n = count.min(self.len());
        // Deque is already O(1)/element — preserve the exact pop_front sequence (incl per-pop
        // hysteresis / quicklist->listpack revert), no quadratic shift to eliminate.
        if matches!(self.repr(), ListRepr::Deque(_)) {
            let mut out = Vec::with_capacity(n);
            for _ in 0..n {
                match self.pop_front() {
                    Some(v) => out.push(v),
                    None => break,
                }
            }
            return out;
        }
        let out = {
            let ListRepr::Packed(p) = self.repr_mut() else {
                unreachable!("repr checked to be Packed")
            };
            p.drain_front_n(n)
        };
        for r in &out {
            self.on_remove_one(r);
        }
        out
    }

    pub fn pop_front_n_with(&mut self, count: usize, mut on_elem: impl FnMut(&[u8])) -> usize {
        let n = count.min(self.len());
        if matches!(self.repr(), ListRepr::Deque(_)) {
            let mut popped = 0usize;
            for _ in 0..n {
                let mut hit = false;
                self.pop_front_with(|val| {
                    if let Some(s) = val {
                        hit = true;
                        on_elem(s);
                    }
                });
                if hit {
                    popped += 1;
                } else {
                    break;
                }
            }
            return popped;
        }
        let (popped, removed_lp_bytes) = {
            let ListRepr::Packed(p) = self.repr_mut() else {
                unreachable!("repr checked to be Packed")
            };
            p.drain_front_n_with(n, on_elem)
        };
        if popped > 0 {
            self.lp_bytes = self
                .lp_bytes
                .saturating_sub(removed_lp_bytes)
                .max(LIST_LP_OVERHEAD);
            self.shrink_hysteresis();
        }
        popped
    }

    /// (cc_fr) Batch [`Self::pop_back`] of up to `count` elements (RPOP count), returned in pop
    /// order (last element first). On the Packed repr this is ONE `drain_back_n` (scan + truncate)
    /// instead of `count` `pop_back`s that each re-scan from the front (`bounds(len-1)`), i.e.
    /// O(count·len). The Deque repr, already O(1)/element, keeps the exact per-`pop_back` sequence.
    /// Byte-identical observable state to calling `pop_back` `count` times (see `pop_front_n`).
    pub fn pop_back_n(&mut self, count: usize) -> Vec<Vec<u8>> {
        let n = count.min(self.len());
        if matches!(self.repr(), ListRepr::Deque(_)) {
            let mut out = Vec::with_capacity(n);
            for _ in 0..n {
                match self.pop_back() {
                    Some(v) => out.push(v),
                    None => break,
                }
            }
            return out;
        }
        let out = {
            let ListRepr::Packed(p) = self.repr_mut() else {
                unreachable!("repr checked to be Packed")
            };
            p.drain_back_n(n)
        };
        for r in &out {
            self.on_remove_one(r);
        }
        out
    }

    pub fn pop_back_n_with(&mut self, count: usize, mut on_elem: impl FnMut(&[u8])) -> usize {
        let n = count.min(self.len());
        if matches!(self.repr(), ListRepr::Deque(_)) {
            let mut popped = 0usize;
            for _ in 0..n {
                let mut hit = false;
                self.pop_back_with(|val| {
                    if let Some(s) = val {
                        hit = true;
                        on_elem(s);
                    }
                });
                if hit {
                    popped += 1;
                } else {
                    break;
                }
            }
            return popped;
        }
        let (popped, removed_lp_bytes) = {
            let ListRepr::Packed(p) = self.repr_mut() else {
                unreachable!("repr checked to be Packed")
            };
            p.drain_back_n_with(n, on_elem)
        };
        if popped > 0 {
            self.lp_bytes = self
                .lp_bytes
                .saturating_sub(removed_lp_bytes)
                .max(LIST_LP_OVERHEAD);
            self.shrink_hysteresis();
        }
        popped
    }

    /// Replace the element at `idx` (LSET); false if out of range. This only
    /// updates the byte accounting and the contents; the listpack→quicklist
    /// conversion is the caller's responsibility via `note_lset_grow`, which
    /// upstream runs BEFORE the index range check. (frankenredis-rc49s/lsetql)
    pub fn set(&mut self, idx: usize, elem: Vec<u8>) -> bool {
        let old_entry_bytes = self.get(idx).map(list_lp_entry_bytes);
        let Some(old_entry_bytes) = old_entry_bytes else {
            return false;
        };
        let base = self.lp_bytes - old_entry_bytes;
        self.lp_bytes = base + list_lp_entry_bytes(&elem);
        let updated = match self.repr_mut() {
            ListRepr::Packed(p) => p.set(idx, &elem),
            ListRepr::Deque(d) => Arc::make_mut(d).set(idx, elem),
        };
        if updated && self.compress_depth != 0 {
            self.enforce_compression();
        }
        updated
    }

    pub fn set_slice(&mut self, idx: usize, elem: &[u8]) -> bool {
        let old_entry_bytes = self.get(idx).map(list_lp_entry_bytes);
        let Some(old_entry_bytes) = old_entry_bytes else {
            return false;
        };
        let base = self.lp_bytes - old_entry_bytes;
        self.lp_bytes = base + list_lp_entry_bytes(elem);
        let updated = match self.repr_mut() {
            ListRepr::Packed(p) => p.set(idx, elem),
            ListRepr::Deque(d) => Arc::make_mut(d).set(idx, elem.to_vec()),
        };
        if updated && self.compress_depth != 0 {
            self.enforce_compression();
        }
        updated
    }

    /// Insert before index `idx` (`idx >= len` appends), matching `VecDeque::insert`.
    /// The caller (LINSERT) makes the conversion decision via `note_command_grow`.
    pub fn insert(&mut self, idx: usize, elem: Vec<u8>) {
        self.add_entry_bytes(&elem);
        self.maybe_promote(elem.len());
        match self.repr_mut() {
            ListRepr::Packed(p) => p.insert(idx, &elem),
            ListRepr::Deque(d) => Arc::make_mut(d).insert(idx, elem),
        }
        if self.compress_depth != 0 {
            self.enforce_compression();
        }
    }

    pub fn insert_slice(&mut self, idx: usize, elem: &[u8]) {
        self.add_entry_bytes(elem);
        self.maybe_promote(elem.len());
        match self.repr_mut() {
            ListRepr::Packed(p) => p.insert(idx, elem),
            ListRepr::Deque(d) => Arc::make_mut(d).insert(idx, elem.to_vec()),
        }
        if self.compress_depth != 0 {
            self.enforce_compression();
        }
    }

    pub fn remove(&mut self, idx: usize) -> Option<Vec<u8>> {
        let removed = match self.repr_mut() {
            ListRepr::Packed(p) => p.remove(idx),
            ListRepr::Deque(d) => Arc::make_mut(d).remove(idx),
        };
        if let Some(ref r) = removed {
            self.on_remove_one(r);
        }
        removed
    }

    pub fn retain(&mut self, mut keep: impl FnMut(&[u8]) -> bool) {
        let before = self.len();
        match self.repr_mut() {
            ListRepr::Packed(p) => p.retain(&mut keep),
            ListRepr::Deque(d) => Arc::make_mut(d).retain(&mut keep),
        }
        if self.len() != before {
            self.on_remove_bulk();
        }
    }

    pub fn clear(&mut self) {
        *self = ListValueFull::default();
    }

    pub(crate) fn from_restored_quicklist2_nodes(nodes: Vec<RestoredListNode>) -> Self {
        Self::from_restored_quicklist2_nodes_with_compress(nodes, -2, 0)
    }

    pub(crate) fn from_restored_quicklist2_nodes_with_compress(
        nodes: Vec<RestoredListNode>,
        fill: i64,
        compress_depth: u32,
    ) -> Self {
        // (frankenredis-10ovx) A multi-node QUICKLIST_2 payload WAS a quicklist:
        // redis only emits >1 node once a list crossed list-max-listpack-size, and
        // RESTORE/RDB-load/replica-sync preserve that encoding (they build what the
        // RDB says; they do NOT merge nodes back into a single listpack on load).
        // fr previously re-derived encoding from total content via
        // rebuild_growth_state, downgrading a crossed-then-shrunk quicklist (e.g.
        // 130→pop→127 @ cap=128, 2 nodes) to listpack — diverging from redis's
        // preserved `quicklist`. Preserve quicklist for multi-node payloads; a
        // single-node payload still re-derives (listpack iff it fits the configured
        // list-max-listpack-size, evaluated later in Store::object_encoding).
        let multi_node = nodes.len() > 1;
        // `from_restored_nodes` folds the growth-state totals during construction,
        // so we set them directly instead of paying `rebuild_growth_state`'s second
        // full walk over every restored element. The assignments below are exactly
        // what that fold would have written. (frankenredis-c92f6)
        let (chunks, raw_total, enc_total) = ChunkedList::from_restored_nodes(nodes);
        let exceeds_fill = if fill == -2 {
            LIST_LP_OVERHEAD + raw_total > LIST_DEFAULT_BUDGET
        } else {
            list_node_exceeds_limit(fill, LIST_LP_OVERHEAD + enc_total, chunks.len() as u64)
        };
        let mut list = ListValueFull {
            repr_state: ListReprState::Ready(ListRepr::Deque(Arc::new(chunks))),
            lp_bytes: LIST_LP_OVERHEAD + enc_total,
            forced_quicklist: multi_node || exceeds_fill,
            fill,
            compress_depth: 0,
            decided_by_write: multi_node,
        };
        if list.forced_quicklist && compress_depth != 0 {
            // Mirror Redis rdb.c:2166-2167: loaded quicklists adopt server.list_compress_depth.
            list.latch_compress_depth(compress_depth);
            let depth = usize::from(list.compress_depth);
            if let ListRepr::Deque(d) = list.repr_mut() {
                let d = Arc::make_mut(d);
                let n = d.chunks.len();
                for (idx, chunk) in d.chunks.iter_mut().enumerate() {
                    let is_interior =
                        n > depth.saturating_mul(2) && idx >= depth && idx < n - depth;
                    if is_interior {
                        chunk.try_compress_lzf();
                    } else {
                        chunk.decompress_in_place();
                    }
                }
            }
        }
        list
    }

    /// Visit every element in order, dispatching on the CHUNK KIND once per chunk instead of once
    /// per element.
    ///
    /// (frankenredis-qj6jn) `iter()` is the right shape for a caller that needs an `Iterator`, but
    /// a full read does not. The disassembly of `emit_list_range`'s loop keeps a five-field
    /// iterator state on the stack and, per element, reloads the discriminant, re-tests it through
    /// a four-way dispatch, and reloads three more fields — about ten instructions of state
    /// shuffling before any element is produced, to re-answer a question (WHICH KIND OF CHUNK IS
    /// THIS) whose answer cannot change inside a chunk. Measured at 42.51 instructions per element
    /// on `LRANGE 0 -1` over a 300-element restored list.
    ///
    /// Hoisting the match to the chunk loop leaves each inner loop walking one concrete container.
    /// ORDER IS IDENTICAL to `iter()` by construction: the same chunk order, the same
    /// `front_biased` reversal, and the same `as_bytes` for a retained span.
    pub(crate) fn for_each_borrowed<'a>(&'a self, mut f: impl FnMut(&'a [u8])) {
        match self.repr() {
            ListRepr::Packed(p) => {
                for elem in p.iter() {
                    f(elem);
                }
            }
            ListRepr::Deque(d) => {
                for chunk in &d.chunks {
                    match chunk {
                        ListChunk::Owned {
                            elems,
                            front_biased,
                            ..
                        } => {
                            if *front_biased {
                                for elem in elems.iter().rev() {
                                    f(elem);
                                }
                            } else {
                                for elem in elems.iter() {
                                    f(elem);
                                }
                            }
                        }
                        ListChunk::Listpack {
                            bytes,
                            entries,
                            integer_bytes,
                        } => {
                            for span in entries.iter() {
                                f(span.as_bytes(bytes, integer_bytes));
                            }
                        }
                        ListChunk::CompressedLzf {
                            compressed,
                            uncompressed_len,
                            decoded,
                            ..
                        } => {
                            let d = decoded.get_or_init(|| {
                                decompress_lzf_listpack_chunk(compressed, *uncompressed_len)
                            });
                            for span in &d.entries {
                                f(span.as_bytes(&d.bytes, &d.integer_bytes));
                            }
                        }
                    }
                }
            }
        }
    }

    pub(crate) fn retained_listpack_chunks(&self) -> Option<Vec<RetainedListpackChunk<'_>>> {
        let ListRepr::Deque(list) = self.repr() else {
            return None;
        };
        let mut chunks = Vec::with_capacity(list.chunks.len());
        for chunk in &list.chunks {
            match chunk {
                ListChunk::Listpack {
                    bytes,
                    entries,
                    integer_bytes,
                } if !entries.is_empty() => {
                    chunks.push(RetainedListpackChunk {
                        bytes: bytes.as_slice(),
                        entries: entries.as_slice(),
                        integer_bytes: integer_bytes.as_slice(),
                    });
                }
                _ => return None,
            }
        }
        (!chunks.is_empty()).then_some(chunks)
    }

    /// (frankenredis-qj6jn) Encode one promoted-list quicklist node, handing the encoder the
    /// length it already knows.
    ///
    /// `node_bytes` is maintained here exactly the way `packed_bytes` is maintained in
    /// `fr_persist::encode_compact_list_quicklist2`: it starts at `LIST_LP_OVERHEAD` (7 — the
    /// same value as `LISTPACK_BLOB_OVERHEAD`) and adds `list_lp_entry_bytes(elem)` per entry,
    /// which is a byte-for-byte twin of `listpack_entry_encoded_len`. So at a flush it IS the
    /// finished blob length and the node buffer never reallocates.
    ///
    /// This is the SECOND of the two call sites that reach the blob encoder. `65e785c95` wired
    /// the fr-persist one and measured −2.90 pct at 40 entries and a NULL at 200; the call
    /// records showed 200-entry lists are promoted and encode through THIS function instead,
    /// at 24,988.8 instr/key. Recomputing a size here would be the O(n) lever already refused
    /// in the ledger — this only passes a number the loop already has.
    ///
    /// The `debug_assert` is the guard that matters: `list_lp_entry_bytes` and
    /// `listpack_entry_encoded_len` are INDEPENDENT implementations of the same size rule, in
    /// different crates, and a drift between them would silently stop the hint being exact. In
    /// release a wrong hint is only a performance bug, never a correctness one, because `Vec`
    /// still grows and the emitted bytes are identical.
    ///
    /// `hint == 0` means UNKNOWN and is passed straight through as "no capacity", which
    /// reproduces the grow-from-empty behaviour. That is not a special case invented here:
    /// `ListChunk::Owned::lp_bytes` already documents `0` as "a mutable path touched the
    /// chunk and the value must be recomputed before append/seal". Recomputing it HERE is
    /// exactly the O(n) lever the ledger already refused, so an unknown length is left
    /// unknown rather than rebuilt.
    #[inline]
    fn encode_node_blob(entries: &[&[u8]], hint: u64) -> Option<Vec<u8>> {
        let capacity = if list_node_capacity_enabled() && hint != 0 {
            usize::try_from(hint).unwrap_or(0)
        } else {
            0
        };
        let blob = fr_persist::encode_listpack_strings_blob_with_capacity(entries, capacity)?;
        debug_assert!(
            hint == 0 || blob.len() as u64 == hint,
            "a non-zero node length hint must equal the finished listpack node length: \
             hint {hint}, emitted {}",
            blob.len()
        );
        Some(blob)
    }

    pub(crate) fn quicklist_packed_nodes(&self, fill: i64) -> Option<Vec<QuicklistPackedNode<'_>>> {
        if let ListRepr::Deque(list) = self.repr() {
            let prefix_len = list.rpush_conversion_prefix_len.min(self.len());
            if prefix_len != 0 {
                let mut nodes = Vec::new();
                let mut entries = Vec::new();
                let mut node_bytes = LIST_LP_OVERHEAD;
                for (index, elem) in self.iter().enumerate() {
                    if index >= prefix_len
                        && !entries.is_empty()
                        && !quicklist_packed_node_accepts_local(
                            entries.len(),
                            node_bytes,
                            elem.len(),
                            fill,
                        )
                    {
                        let blob = Self::encode_node_blob(&entries, node_bytes)?;
                        let uncompressed_len = blob.len();
                        nodes.push(QuicklistPackedNode {
                            payload: QuicklistPackedNodePayload::Raw(Cow::Owned(blob)),
                            uncompressed_len,
                        });
                        entries.clear();
                        node_bytes = LIST_LP_OVERHEAD;
                    }
                    node_bytes += list_lp_entry_bytes(elem);
                    entries.push(elem);
                }
                if !entries.is_empty() {
                    let blob = Self::encode_node_blob(&entries, node_bytes)?;
                    let uncompressed_len = blob.len();
                    nodes.push(QuicklistPackedNode {
                        payload: QuicklistPackedNodePayload::Raw(Cow::Owned(blob)),
                        uncompressed_len,
                    });
                }
                return (!nodes.is_empty()).then_some(nodes);
            }
        }

        let ListRepr::Deque(list) = self.repr() else {
            return None;
        };
        let preserve_compressed_layout = self.compress_depth != 0;
        let mut nodes = Vec::with_capacity(list.chunks.len());
        for chunk in &list.chunks {
            // (frankenredis-qj6jn) `first_len` used to feed the maximal-packing refusal removed
            // below; nothing reads it now, so it is no longer computed.
            match chunk {
                ListChunk::CompressedLzf {
                    compressed,
                    uncompressed_len,
                    entry_count,
                    ..
                } if *entry_count > 0 => {
                    if !preserve_compressed_layout
                        && list_node_exceeds_limit(
                            fill,
                            *uncompressed_len as u64,
                            *entry_count as u64,
                        )
                    {
                        return None;
                    }
                    nodes.push(QuicklistPackedNode {
                        payload: QuicklistPackedNodePayload::Lzf {
                            compressed: Cow::Borrowed(compressed.as_slice()),
                            uncompressed_len: *uncompressed_len,
                        },
                        uncompressed_len: *uncompressed_len,
                    });
                }
                ListChunk::Listpack { bytes, entries, .. } if !entries.is_empty() => {
                    if !preserve_compressed_layout
                        && list_node_exceeds_limit(fill, bytes.len() as u64, entries.len() as u64)
                    {
                        return None;
                    }
                    nodes.push(QuicklistPackedNode {
                        payload: QuicklistPackedNodePayload::Raw(Cow::Borrowed(bytes.as_slice())),
                        uncompressed_len: bytes.len(),
                    });
                }
                ListChunk::Owned {
                    elems,
                    front_biased,
                    lp_bytes,
                } if !elems.is_empty() => {
                    // (frankenredis-qj6jn) REJECT BEFORE ENCODING. This arm used to build the
                    // node blob and only then let the shared `list_node_exceeds_limit` check
                    // below reject it — and that check returns None for the WHOLE list, so every
                    // blob encoded up to that point was thrown away and the caller's fallback
                    // accumulator re-encoded the entire list from scratch.
                    //
                    // The chunk already carries `lp_bytes`, its EXACT listpack length: the line
                    // below hands it to `encode_node_blob` as the capacity that must be right,
                    // and reversing for `front_biased` permutes entries without changing their
                    // encoded sizes. So the limit is decidable from state the chunk already
                    // holds, and the encode is pure waste on the rejecting path.
                    //
                    // Attributed cost of the discarded pass, differencing (build+dump) against
                    // (build only) at fill 128 / 300 elements: `encode_listpack_string_entry`
                    // 7,800 + `encode_listpack_backlen` 4,500 + `encode_listpack_strings_blob`
                    // 5,727 instr/key in fr_persist, on a 139,595 instr/key DUMP.
                    // Mutation paths (LPOP/pop_front/make_mut) ZERO lp_bytes on
                    // front-biased chunks to mark the total dirty; every other
                    // consumer re-derives it via owned_listpack_bytes — this arm
                    // must too, or a DEBUG SAVE after an LPOP trips the
                    // exactness assertion on the freshly encoded blob.
                    // (frankenredis-rc-blocking-wake-family: found by
                    // unit/type/list — DEBUG RELOAD + LPOP + SAVE)
                    let lp_bytes = if *lp_bytes == 0 {
                        owned_listpack_bytes(elems)
                    } else {
                        *lp_bytes
                    };
                    if !preserve_compressed_layout
                        && list_node_exceeds_limit(fill, lp_bytes, elems.len() as u64)
                    {
                        return None;
                    }
                    let slices: Vec<&[u8]> = if *front_biased {
                        elems.iter().rev().map(Vec::as_slice).collect()
                    } else {
                        elems.iter().map(Vec::as_slice).collect()
                    };
                    let blob = Self::encode_node_blob(&slices, lp_bytes)?;
                    debug_assert_eq!(
                        blob.len() as u64,
                        lp_bytes,
                        "lp_bytes must be the EXACT blob length; the early reject above relies on it"
                    );
                    let uncompressed_len = blob.len();
                    nodes.push(QuicklistPackedNode {
                        payload: QuicklistPackedNodePayload::Raw(Cow::Owned(blob)),
                        uncompressed_len,
                    });
                }
                _ => return None,
            }
        }
        (!nodes.is_empty()).then_some(nodes)
    }

    #[must_use]
    pub fn has_compressed_quicklist_nodes(&self) -> bool {
        if self.compress_depth == 0 {
            return false;
        }
        let ListRepr::Deque(list) = self.repr() else {
            return false;
        };
        list.chunks
            .iter()
            .any(|chunk| matches!(chunk, ListChunk::CompressedLzf { .. }))
    }

    /// Per-chunk payload byte sizes for `MEMORY USAGE` on quicklists with
    /// `list-compress-depth > 0`, mirroring Redis `object.c:1020-1028`.
    /// Each compressed chunk contributes `8 (sizeof(quicklistLZF)) + compressed.len()`,
    /// matching `zmalloc_size(node->entry)`.
    #[must_use]
    pub(crate) fn quicklist_node_memory_sizes(&self) -> Option<Vec<usize>> {
        if self.compress_depth == 0 {
            return None;
        }
        let ListRepr::Deque(list) = self.repr() else {
            return None;
        };
        if list.chunks.is_empty() {
            return None;
        }
        const REDIS_QUICKLIST_LZF_HEADER_BYTES: usize = 8;
        let mut sizes = Vec::with_capacity(list.chunks.len());
        for chunk in &list.chunks {
            let sz = match chunk {
                ListChunk::CompressedLzf { compressed, .. } => {
                    REDIS_QUICKLIST_LZF_HEADER_BYTES.saturating_add(compressed.len())
                }
                ListChunk::Listpack { bytes, .. } => bytes.len(),
                ListChunk::Owned {
                    elems, lp_bytes, ..
                } => {
                    let b = if *lp_bytes == 0 {
                        owned_listpack_bytes(elems)
                    } else {
                        *lp_bytes
                    };
                    b as usize
                }
            };
            sizes.push(sz);
        }
        Some(sizes)
    }

    #[must_use]
    pub fn quicklist_packed_node_blobs(&self, fill: i64) -> Option<Vec<Vec<u8>>> {
        self.quicklist_packed_nodes(fill).map(|nodes| {
            nodes
                .into_iter()
                .map(|node| match node.payload {
                    QuicklistPackedNodePayload::Raw(bytes) => bytes.into_owned(),
                    QuicklistPackedNodePayload::Lzf {
                        compressed,
                        uncompressed_len,
                    } => fr_persist::lzf_decompress(&compressed, uncompressed_len)
                        .expect("internally LZF-compressed quicklist node must decompress"),
                })
                .collect()
        })
    }

    #[must_use]
    pub fn quicklist_packed_node_cows(&self, fill: i64) -> Option<Vec<Cow<'_, [u8]>>> {
        self.quicklist_packed_nodes(fill).map(|nodes| {
            nodes
                .into_iter()
                .map(|node| match node.payload {
                    QuicklistPackedNodePayload::Raw(bytes) => bytes,
                    QuicklistPackedNodePayload::Lzf {
                        compressed,
                        uncompressed_len,
                    } => Cow::Owned(
                        fr_persist::lzf_decompress(&compressed, uncompressed_len)
                            .expect("internally LZF-compressed quicklist node must decompress"),
                    ),
                })
                .collect()
        })
    }

    #[must_use]
    pub fn iter(&self) -> ListValueIter<'_> {
        match self.repr() {
            ListRepr::Packed(p) => ListValueIter::Packed(p.iter()),
            ListRepr::Deque(d) => ListValueIter::Deque(d.iter()),
        }
    }

    /// Forward iterator starting at element index `start`, seeking at the chunk
    /// level for the large (quicklist) encoding so LRANGE with a deep start is
    /// O(start/chunk + count) not O(start). (frankenredis-3r9lz)
    pub fn iter_from(&self, start: usize) -> ListValueIter<'_> {
        match self.repr() {
            ListRepr::Packed(p) => ListValueIter::Packed(p.iter_from(start)),
            ListRepr::Deque(d) => ListValueIter::Deque(d.iter_from(start)),
        }
    }

    /// Back-to-front iterator. For the large (quicklist) encoding this is O(n)
    /// via the chunk reverse-iterator; a reverse scan with repeated `get(i)`
    /// would be O(n*chunks). The packed encoding is bounded small, so collecting
    /// its borrowed refs to reverse them is trivial. (frankenredis-gjyzr)
    pub fn iter_rev(&self) -> ListValueRevIter<'_> {
        match self.repr() {
            ListRepr::Packed(p) => {
                ListValueRevIter::Packed(p.iter().collect::<Vec<&[u8]>>().into_iter().rev())
            }
            ListRepr::Deque(d) => ListValueRevIter::Deque(d.iter_rev()),
        }
    }
}

/// Borrowing reverse iterator over list elements, back to front.
pub enum ListValueRevIter<'a> {
    Packed(std::iter::Rev<std::vec::IntoIter<&'a [u8]>>),
    Deque(ChunkedListRevIter<'a>),
}

impl<'a> Iterator for ListValueRevIter<'a> {
    type Item = &'a [u8];
    fn next(&mut self) -> Option<&'a [u8]> {
        match self {
            ListValueRevIter::Packed(it) => it.next(),
            ListValueRevIter::Deque(it) => it.next(),
        }
    }
}

/// Single-indirection 16-byte list handle (`Box<dyn ListStorage>`), stored
/// inline inside `Value::List` without an outer `Box`. Small default-fill lists
/// live in one mimalloc-aligned [`PackedSlab`] (with uniform-length zero-varint
/// stride packing when all elements share one length `<= 64`, seamlessly
/// switching to varint mode on mixed lengths), promoting to [`ListValueFull`]
/// when thresholds or non-default quicklist metadata are needed.
pub struct ListValue(Box<dyn ListStorage>);

const _: () = assert!(
    std::mem::size_of::<ListValue>() == 16,
    "ListValue must be a 16-byte single-indirection handle so Value::List fits inline in 24 B"
);

enum ListView<'a> {
    Empty,
    Packed {
        header: PackedHeader,
        data: &'a [u8],
    },
    Full(&'a ListValueFull),
}

enum ListViewMut<'a> {
    Empty,
    PackedSlab {
        header: &'a mut PackedHeader,
        data: &'a mut [u8],
    },
    Full(&'a mut ListValueFull),
}

trait ListStorage: std::fmt::Debug + Send {
    fn view(&self) -> ListView<'_>;
    fn view_mut(&mut self) -> ListViewMut<'_>;
    fn clone_boxed(&self) -> Box<dyn ListStorage>;
    fn allocated_heap_bytes(&self) -> usize;
}

impl ListStorage for EmptySlab {
    #[inline]
    fn view(&self) -> ListView<'_> {
        ListView::Empty
    }
    #[inline]
    fn view_mut(&mut self) -> ListViewMut<'_> {
        ListViewMut::Empty
    }
    fn clone_boxed(&self) -> Box<dyn ListStorage> {
        Box::new(EmptySlab)
    }
    #[inline]
    fn allocated_heap_bytes(&self) -> usize {
        0
    }
}

impl<const N: usize> ListStorage for PackedSlab<N> {
    #[inline]
    fn view(&self) -> ListView<'_> {
        ListView::Packed {
            header: self.header,
            data: &self.data[..usize::from(self.header.byte_len)],
        }
    }
    #[inline]
    fn view_mut(&mut self) -> ListViewMut<'_> {
        ListViewMut::PackedSlab {
            header: &mut self.header,
            data: &mut self.data,
        }
    }
    fn clone_boxed(&self) -> Box<dyn ListStorage> {
        Box::new(*self)
    }
    #[inline]
    fn allocated_heap_bytes(&self) -> usize {
        mimalloc_size_class(std::mem::size_of::<Self>())
    }
}

impl ListStorage for FallbackPacked {
    #[inline]
    fn view(&self) -> ListView<'_> {
        ListView::Packed {
            header: self.header,
            data: &self.data,
        }
    }
    #[inline]
    fn view_mut(&mut self) -> ListViewMut<'_> {
        unreachable!("FallbackPacked is never used directly for ListValue")
    }
    fn clone_boxed(&self) -> Box<dyn ListStorage> {
        Box::new(self.clone())
    }
    #[inline]
    fn allocated_heap_bytes(&self) -> usize {
        mimalloc_size_class(std::mem::size_of::<Self>())
            .saturating_add(mimalloc_size_class(self.data.capacity()))
    }
}

impl ListStorage for ListValueFull {
    #[inline]
    fn view(&self) -> ListView<'_> {
        ListView::Full(self)
    }
    #[inline]
    fn view_mut(&mut self) -> ListViewMut<'_> {
        ListViewMut::Full(self)
    }
    fn clone_boxed(&self) -> Box<dyn ListStorage> {
        Box::new(self.clone())
    }
    #[inline]
    fn allocated_heap_bytes(&self) -> usize {
        mimalloc_size_class(std::mem::size_of::<Self>()).saturating_add(self.inner_heap_bytes())
    }
}

define_packed_slab_allocator!(alloc_list_packed_slab, ListStorage);

#[inline]
fn packed_list_iter(header: PackedHeader, data: &[u8]) -> PackedListIter<'_> {
    PackedListIter {
        buf: data,
        pos: 0,
        remaining: usize::from(header.count),
        fixed_elem_len: header.arg0,
    }
}

#[inline]
fn packed_list_iter_from(header: PackedHeader, data: &[u8], start: usize) -> PackedListIter<'_> {
    let count = usize::from(header.count);
    if start >= count {
        return PackedListIter {
            buf: &[],
            pos: 0,
            remaining: 0,
            fixed_elem_len: header.arg0,
        };
    }
    if header.arg0 != PACKED_VARINT_MODE {
        let flen = usize::from(header.arg0);
        return PackedListIter {
            buf: data,
            pos: start * flen,
            remaining: count - start,
            fixed_elem_len: header.arg0,
        };
    }
    let mut it = packed_list_iter(header, data);
    for _ in 0..start {
        if it.next().is_none() {
            break;
        }
    }
    it
}

fn packed_list_bounds(
    header: PackedHeader,
    data: &[u8],
    idx: usize,
) -> Option<(usize, usize, usize)> {
    if idx >= usize::from(header.count) {
        return None;
    }
    if header.arg0 != PACKED_VARINT_MODE {
        let flen = usize::from(header.arg0);
        let start = idx * flen;
        return Some((start, start, start + flen));
    }
    let mut pos = 0;
    for _ in 0..idx {
        let (elen, e_start) = read_varint(data, pos);
        pos = e_start + elen;
    }
    let record_start = pos;
    let (elen, e_start) = read_varint(data, pos);
    Some((record_start, e_start, e_start + elen))
}

fn packed_list_to_varint_bytes(header: PackedHeader, data: &[u8]) -> Vec<u8> {
    if header.arg0 == PACKED_VARINT_MODE {
        return data.to_vec();
    }
    let flen = usize::from(header.arg0);
    let count = usize::from(header.count);
    let mut out = Vec::with_capacity(data.len() + count);
    let mut pos = 0;
    for _ in 0..count {
        write_varint(&mut out, flen);
        out.extend_from_slice(&data[pos..pos + flen]);
        pos += flen;
    }
    out
}

impl Clone for ListValue {
    fn clone(&self) -> Self {
        Self(self.0.clone_boxed())
    }
}

impl std::fmt::Debug for ListValue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.0.view() {
            ListView::Empty => f.write_str("ListValue::Packed(empty)"),
            ListView::Packed { header, .. } => f
                .debug_struct("ListValue::Packed")
                .field("len", &header.count)
                .field("byte_len", &header.byte_len)
                .field("fixed_elem_len", &header.arg0)
                .field("lp_bytes", &header.aux)
                .finish(),
            ListView::Full(full) => full.fmt(f),
        }
    }
}

impl Default for ListValue {
    fn default() -> Self {
        Self(Box::new(EmptySlab))
    }
}

impl ListValue {
    #[must_use]
    #[inline]
    pub fn is_packed(&self) -> bool {
        match self.0.view() {
            ListView::Empty | ListView::Packed { .. } => true,
            ListView::Full(f) => matches!(f.repr(), ListRepr::Packed(_)),
        }
    }

    #[cfg(test)]
    fn full_ref(&self) -> Option<&ListValueFull> {
        match self.0.view() {
            ListView::Full(f) => Some(f),
            _ => None,
        }
    }

    #[cfg(test)]
    fn rebuild_growth_state(&mut self) {
        self.materialize_full().rebuild_growth_state();
    }

    #[must_use]
    #[inline]
    pub fn is_deque(&self) -> bool {
        match self.0.view() {
            ListView::Empty | ListView::Packed { .. } => false,
            ListView::Full(f) => matches!(f.repr(), ListRepr::Deque(_)),
        }
    }

    /// Exact mimalloc-rounded heap bytes owned by this list value (excluding
    /// the 16-byte inline handle stored inside `Value::List`).
    #[must_use]
    #[inline]
    pub fn allocated_heap_bytes(&self) -> usize {
        self.0.allocated_heap_bytes()
    }

    fn materialize_full(&mut self) -> &mut ListValueFull {
        let converted = match self.0.view() {
            ListView::Empty => Some(ListValueFull::default()),
            ListView::Packed { header, data } => {
                Some(ListValueFull::from_packed_slab(header, data))
            }
            ListView::Full(_) => None,
        };
        if let Some(full) = converted {
            self.0 = Box::new(full);
        }
        match self.0.view_mut() {
            ListViewMut::Full(full) => full,
            _ => unreachable!("list was materialized to ListValueFull"),
        }
    }

    /// Build a fresh `ListValue` in a single mimalloc-aligned `PackedSlab` when
    /// `values` fit the small default-fill packed tier, returning `(list, raw_add)`.
    #[must_use]
    pub fn try_from_packed_slice<M: AsRef<[u8]>>(
        values: &[M],
        fill: i64,
        reverse: bool,
    ) -> Option<(Self, u64)> {
        if fill != -2 || values.len() > PACKED_MAX_ENTRIES {
            return None;
        }
        if values.is_empty() {
            return Some((Self::default(), 0));
        }
        let first_len = values[0].as_ref().len();
        let mut all_fixed = first_len <= PACKED_MAX_VALUE;
        let mut raw_add = 0_u64;
        let mut lp_bytes = LIST_LP_OVERHEAD;
        for v in values {
            let b = v.as_ref();
            if b.len() > PACKED_MAX_VALUE {
                return None;
            }
            if b.len() != first_len {
                all_fixed = false;
            }
            raw_add += b.len() as u64;
            lp_bytes += list_lp_entry_bytes(b);
        }
        if lp_bytes > u64::from(u16::MAX)
            || list_node_exceeds_limit(-2, LIST_LP_OVERHEAD + raw_add, values.len() as u64)
        {
            return None;
        }
        let raw_usize = raw_add as usize;
        let needed = if all_fixed {
            raw_usize
        } else {
            raw_usize + values.len()
        };
        if needed > MAX_PACKED_SLAB_DATA {
            return None;
        }
        let header = PackedHeader {
            byte_len: needed as u16,
            count: values.len() as u16,
            arg0: if all_fixed {
                first_len as u8
            } else {
                PACKED_VARINT_MODE
            },
            arg1: 0,
            aux: lp_bytes as u16,
        };
        let storage = alloc_list_packed_slab(needed, header, raw_usize, |dst| {
            let mut pos = 0;
            if all_fixed {
                if reverse {
                    for v in values.iter().rev() {
                        let b = v.as_ref();
                        dst[pos..pos + first_len].copy_from_slice(b);
                        pos += first_len;
                    }
                } else {
                    for v in values {
                        let b = v.as_ref();
                        dst[pos..pos + first_len].copy_from_slice(b);
                        pos += first_len;
                    }
                }
            } else if reverse {
                for v in values.iter().rev() {
                    let b = v.as_ref();
                    dst[pos] = b.len() as u8;
                    pos += 1;
                    dst[pos..pos + b.len()].copy_from_slice(b);
                    pos += b.len();
                }
            } else {
                for v in values {
                    let b = v.as_ref();
                    dst[pos] = b.len() as u8;
                    pos += 1;
                    dst[pos..pos + b.len()].copy_from_slice(b);
                    pos += b.len();
                }
            }
        });
        Some((Self(storage), raw_add))
    }

    #[must_use]
    pub fn with_packed_capacity_for<M: AsRef<[u8]>>(values: &[M]) -> (Self, bool) {
        if values.len() <= PACKED_MAX_ENTRIES {
            let mut raw_bytes = 0_usize;
            let mut first_len: Option<usize> = None;
            let mut all_fixed = true;
            for v in values {
                let len = v.as_ref().len();
                if len > PACKED_MAX_VALUE {
                    return (Self::default(), false);
                }
                match first_len {
                    None => first_len = Some(len),
                    Some(fl) if fl != len => all_fixed = false,
                    _ => {}
                }
                raw_bytes += len;
            }
            let needed = if all_fixed {
                raw_bytes
            } else {
                raw_bytes + values.len()
            };
            if needed == 0 {
                return (Self::default(), true);
            }
            if needed <= MAX_PACKED_SLAB_DATA {
                let header = PackedHeader {
                    byte_len: 0,
                    count: 0,
                    arg0: if all_fixed {
                        first_len.unwrap_or(0) as u8
                    } else {
                        PACKED_VARINT_MODE
                    },
                    arg1: 0,
                    aux: LIST_LP_OVERHEAD as u16,
                };
                let storage = alloc_list_packed_slab(needed, header, 0, |_| {});
                return (Self(storage), true);
            }
        }
        (Self::default(), false)
    }

    #[must_use]
    pub fn retained_rdb_body(&self) -> Option<&[u8]> {
        match self.0.view() {
            ListView::Full(f) => f.retained_rdb_body(),
            ListView::Empty | ListView::Packed { .. } => None,
        }
    }

    #[must_use]
    pub(crate) fn retained_quicklist2_from_totals(
        raw_total: u64,
        enc_total: u64,
        len: usize,
        multi_node: bool,
        raw: Vec<u8>,
    ) -> Option<Self> {
        ListValueFull::retained_quicklist2_from_totals(raw_total, enc_total, len, multi_node, raw)
            .map(|f| Self(Box::new(f)))
    }

    #[must_use]
    pub const fn empty_listpack_bytes() -> u64 {
        LIST_LP_OVERHEAD
    }

    pub fn adopt_fill(&mut self, fill: i64) {
        if fill == -2 && !matches!(self.0.view(), ListView::Full(_)) {
            return;
        }
        self.materialize_full().adopt_fill(fill);
    }

    pub fn note_command_grow(&mut self, lp_before_command: u64, raw_add: u64, fill: i64) {
        self.note_command_grow_with_compress(lp_before_command, raw_add, fill, 0);
    }

    pub fn note_command_grow_with_compress(
        &mut self,
        lp_before_command: u64,
        raw_add: u64,
        fill: i64,
        compress_depth: u32,
    ) {
        if fill == -2 {
            let count = self.len() as u64;
            if !list_node_exceeds_limit(-2, lp_before_command + raw_add, count) {
                match self.0.view_mut() {
                    ListViewMut::PackedSlab { header, .. } => {
                        header.arg1 |= 1;
                        return;
                    }
                    ListViewMut::Empty => {
                        // Preserve decided_by_write on non-empty or materialize only if needed.
                        self.materialize_full().note_command_grow_with_compress(
                            lp_before_command,
                            raw_add,
                            fill,
                            compress_depth,
                        );
                        return;
                    }
                    ListViewMut::Full(f) => {
                        f.note_command_grow_with_compress(
                            lp_before_command,
                            raw_add,
                            fill,
                            compress_depth,
                        );
                        return;
                    }
                }
            }
        }
        self.materialize_full().note_command_grow_with_compress(
            lp_before_command,
            raw_add,
            fill,
            compress_depth,
        );
    }

    pub fn note_rpush_command_grow(
        &mut self,
        lp_before_command: u64,
        raw_add: u64,
        added_count: usize,
        fill: i64,
    ) {
        self.note_rpush_command_grow_with_compress(
            lp_before_command,
            raw_add,
            added_count,
            fill,
            0,
        );
    }

    pub fn note_rpush_command_grow_with_compress(
        &mut self,
        lp_before_command: u64,
        raw_add: u64,
        added_count: usize,
        fill: i64,
        compress_depth: u32,
    ) {
        if fill == -2 {
            let count = self.len() as u64;
            if !list_node_exceeds_limit(-2, lp_before_command + raw_add, count)
                && let ListViewMut::PackedSlab { header, .. } = self.0.view_mut()
            {
                header.arg1 |= 1;
                return;
            }
        }
        self.materialize_full()
            .note_rpush_command_grow_with_compress(
                lp_before_command,
                raw_add,
                added_count,
                fill,
                compress_depth,
            );
    }

    pub fn note_lset_grow(&mut self, value_raw_len: u64, fill: i64) {
        self.note_lset_grow_with_compress(value_raw_len, fill, 0);
    }

    pub fn note_lset_grow_with_compress(
        &mut self,
        value_raw_len: u64,
        fill: i64,
        compress_depth: u32,
    ) {
        if fill == -2 {
            let lp_now = self.listpack_byte_len();
            let count = self.len() as u64 + 1;
            if !list_node_exceeds_limit(-2, lp_now + value_raw_len, count)
                && let ListViewMut::PackedSlab { header, .. } = self.0.view_mut()
            {
                header.arg1 |= 1;
                return;
            }
        }
        self.materialize_full()
            .note_lset_grow_with_compress(value_raw_len, fill, compress_depth);
    }

    #[must_use]
    pub fn compress_depth(&self) -> u16 {
        match self.0.view() {
            ListView::Empty | ListView::Packed { .. } => 0,
            ListView::Full(f) => f.compress_depth(),
        }
    }

    #[must_use]
    pub fn has_compressed_quicklist_nodes(&self) -> bool {
        match self.0.view() {
            ListView::Empty | ListView::Packed { .. } => false,
            ListView::Full(f) => f.has_compressed_quicklist_nodes(),
        }
    }

    #[must_use]
    pub(crate) fn quicklist_node_memory_sizes(&self) -> Option<Vec<usize>> {
        match self.0.view() {
            ListView::Empty | ListView::Packed { .. } => None,
            ListView::Full(f) => f.quicklist_node_memory_sizes(),
        }
    }

    pub fn note_lset_shrink(&mut self) {
        if let ListViewMut::Full(f) = self.0.view_mut() {
            f.note_lset_shrink();
        }
    }

    #[must_use]
    pub fn forced_for_fill(&self, fill: i64) -> bool {
        match self.0.view() {
            ListView::Empty | ListView::Packed { .. } => false,
            ListView::Full(f) => f.forced_for_fill(fill),
        }
    }

    #[must_use]
    pub fn reports_quicklist_default(&self) -> bool {
        match self.0.view() {
            ListView::Empty | ListView::Packed { .. } => false,
            ListView::Full(f) => f.reports_quicklist_default(),
        }
    }

    #[must_use]
    pub fn encoding_decided_by_write(&self) -> bool {
        match self.0.view() {
            ListView::Empty => false,
            ListView::Packed { header, .. } => (header.arg1 & 1) != 0,
            ListView::Full(f) => f.encoding_decided_by_write(),
        }
    }

    #[must_use]
    pub fn is_forced_quicklist(&self) -> bool {
        match self.0.view() {
            ListView::Empty | ListView::Packed { .. } => false,
            ListView::Full(f) => f.is_forced_quicklist(),
        }
    }

    #[must_use]
    pub fn listpack_byte_len(&self) -> u64 {
        match self.0.view() {
            ListView::Empty => LIST_LP_OVERHEAD,
            ListView::Packed { header, .. } => u64::from(header.aux),
            ListView::Full(f) => f.listpack_byte_len(),
        }
    }

    #[must_use]
    pub fn len(&self) -> usize {
        match self.0.view() {
            ListView::Empty => 0,
            ListView::Packed { header, .. } => usize::from(header.count),
            ListView::Full(f) => f.len(),
        }
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    #[must_use]
    pub fn get(&self, idx: usize) -> Option<&[u8]> {
        match self.0.view() {
            ListView::Empty => None,
            ListView::Packed { header, data } => {
                packed_list_bounds(header, data, idx).map(|(_, es, ee)| &data[es..ee])
            }
            ListView::Full(f) => f.get(idx),
        }
    }

    pub fn bulk_from_back(values: Vec<Vec<u8>>, fill: i64) -> (Self, u64) {
        if let Some(res) = Self::try_from_packed_slice(&values, fill, false) {
            return res;
        }
        let (full, raw) = ListValueFull::bulk_from_back(values, fill);
        (Self(Box::new(full)), raw)
    }

    fn packed_push(&mut self, elem: &[u8], front: bool) {
        let entry_bytes = list_lp_entry_bytes(elem);
        if matches!(self.0.view(), ListView::Empty) {
            if elem.len() > PACKED_MAX_VALUE || LIST_LP_OVERHEAD + entry_bytes > u64::from(u16::MAX)
            {
                let full = self.materialize_full();
                if front {
                    full.push_front_borrowed(elem);
                } else {
                    full.push_back_borrowed(elem);
                }
                return;
            }
            let header = PackedHeader {
                byte_len: elem.len() as u16,
                count: 1,
                arg0: elem.len() as u8,
                arg1: 0,
                aux: (LIST_LP_OVERHEAD + entry_bytes) as u16,
            };
            self.0 = alloc_list_packed_slab(elem.len(), header, elem.len(), |dst| {
                dst.copy_from_slice(elem);
            });
            return;
        }

        enum Action {
            Done,
            MaterializeFull,
            ReallocFixed {
                new_lp: u16,
            },
            ReallocVarint {
                new_buf: Vec<u8>,
                new_count: u16,
                new_lp: u16,
                flags: u8,
            },
        }

        let action = match self.0.view_mut() {
            ListViewMut::PackedSlab { header, data } => {
                let new_lp_u64 = u64::from(header.aux) + entry_bytes;
                if usize::from(header.count) >= PACKED_MAX_ENTRIES
                    || elem.len() > PACKED_MAX_VALUE
                    || new_lp_u64 > u64::from(u16::MAX)
                {
                    Action::MaterializeFull
                } else {
                    let active_len = usize::from(header.byte_len);
                    let new_lp = new_lp_u64 as u16;
                    if header.arg0 != PACKED_VARINT_MODE {
                        let flen = usize::from(header.arg0);
                        if header.count == 0 {
                            // Pre-sized empty slab from `with_packed_capacity_for`.
                            if elem.len() == flen && elem.len() <= data.len() {
                                data[..flen].copy_from_slice(elem);
                                header.byte_len = flen as u16;
                                header.count = 1;
                                header.aux = new_lp;
                                Action::Done
                            } else if elem.len() <= data.len() {
                                data[..elem.len()].copy_from_slice(elem);
                                header.byte_len = elem.len() as u16;
                                header.count = 1;
                                header.arg0 = elem.len() as u8;
                                header.aux = new_lp;
                                Action::Done
                            } else {
                                Action::ReallocFixed { new_lp }
                            }
                        } else if elem.len() == flen {
                            let new_active = active_len + flen;
                            if new_active <= data.len() {
                                if front {
                                    data.copy_within(0..active_len, flen);
                                    data[..flen].copy_from_slice(elem);
                                } else {
                                    data[active_len..new_active].copy_from_slice(elem);
                                }
                                header.byte_len = new_active as u16;
                                header.count += 1;
                                header.aux = new_lp;
                                Action::Done
                            } else if new_active > MAX_PACKED_SLAB_DATA {
                                Action::MaterializeFull
                            } else {
                                Action::ReallocFixed { new_lp }
                            }
                        } else {
                            let mut new_buf = Vec::with_capacity(
                                active_len + usize::from(header.count) + elem.len() + 2,
                            );
                            if front {
                                write_varint(&mut new_buf, elem.len());
                                new_buf.extend_from_slice(elem);
                            }
                            let existing =
                                packed_list_to_varint_bytes(*header, &data[..active_len]);
                            new_buf.extend_from_slice(&existing);
                            if !front {
                                write_varint(&mut new_buf, elem.len());
                                new_buf.extend_from_slice(elem);
                            }
                            if new_buf.len() > MAX_PACKED_SLAB_DATA {
                                Action::MaterializeFull
                            } else {
                                Action::ReallocVarint {
                                    new_buf,
                                    new_count: header.count + 1,
                                    new_lp,
                                    flags: header.arg1,
                                }
                            }
                        }
                    } else {
                        let (prefix, plen) = encode_varint_array(elem.len());
                        let rec_len = plen + elem.len();
                        let new_active = active_len + rec_len;
                        if new_active <= data.len() {
                            if front {
                                data.copy_within(0..active_len, rec_len);
                                data[..plen].copy_from_slice(&prefix[..plen]);
                                data[plen..rec_len].copy_from_slice(elem);
                            } else {
                                data[active_len..active_len + plen]
                                    .copy_from_slice(&prefix[..plen]);
                                data[active_len + plen..new_active].copy_from_slice(elem);
                            }
                            header.byte_len = new_active as u16;
                            header.count += 1;
                            header.aux = new_lp;
                            Action::Done
                        } else if new_active > MAX_PACKED_SLAB_DATA {
                            Action::MaterializeFull
                        } else {
                            let mut new_buf = Vec::with_capacity(new_active);
                            if front {
                                new_buf.extend_from_slice(&prefix[..plen]);
                                new_buf.extend_from_slice(elem);
                                new_buf.extend_from_slice(&data[..active_len]);
                            } else {
                                new_buf.extend_from_slice(&data[..active_len]);
                                new_buf.extend_from_slice(&prefix[..plen]);
                                new_buf.extend_from_slice(elem);
                            }
                            Action::ReallocVarint {
                                new_buf,
                                new_count: header.count + 1,
                                new_lp,
                                flags: header.arg1,
                            }
                        }
                    }
                }
            }
            ListViewMut::Full(_) | ListViewMut::Empty => unreachable!(),
        };

        match action {
            Action::Done => {}
            Action::MaterializeFull => {
                let full = self.materialize_full();
                if front {
                    full.push_front_borrowed(elem);
                } else {
                    full.push_back_borrowed(elem);
                }
            }
            Action::ReallocFixed { new_lp } => {
                let ListView::Packed { header, data } = self.0.view() else {
                    unreachable!();
                };
                let new_len = data.len() + elem.len();
                let new_header = PackedHeader {
                    byte_len: new_len as u16,
                    count: header.count + 1,
                    arg0: elem.len() as u8,
                    arg1: header.arg1,
                    aux: new_lp,
                };
                self.0 = alloc_list_packed_slab(new_len, new_header, new_len, |dst| {
                    if front {
                        dst[..elem.len()].copy_from_slice(elem);
                        dst[elem.len()..].copy_from_slice(data);
                    } else {
                        dst[..data.len()].copy_from_slice(data);
                        dst[data.len()..].copy_from_slice(elem);
                    }
                });
            }
            Action::ReallocVarint {
                new_buf,
                new_count,
                new_lp,
                flags,
            } => {
                let new_header = PackedHeader {
                    byte_len: new_buf.len() as u16,
                    count: new_count,
                    arg0: PACKED_VARINT_MODE,
                    arg1: flags,
                    aux: new_lp,
                };
                self.0 = alloc_list_packed_slab(new_buf.len(), new_header, new_buf.len(), |dst| {
                    dst.copy_from_slice(&new_buf);
                });
            }
        }
    }

    pub fn push_back(&mut self, elem: Vec<u8>) {
        if let ListViewMut::Full(f) = self.0.view_mut() {
            f.push_back(elem);
            return;
        }
        self.packed_push(&elem, false);
    }

    pub fn push_front(&mut self, elem: Vec<u8>) {
        if let ListViewMut::Full(f) = self.0.view_mut() {
            f.push_front(elem);
            return;
        }
        self.packed_push(&elem, true);
    }

    pub fn push_back_borrowed(&mut self, elem: &[u8]) {
        if let ListViewMut::Full(f) = self.0.view_mut() {
            f.push_back_borrowed(elem);
            return;
        }
        self.packed_push(elem, false);
    }

    pub fn push_front_borrowed(&mut self, elem: &[u8]) {
        if let ListViewMut::Full(f) = self.0.view_mut() {
            f.push_front_borrowed(elem);
            return;
        }
        self.packed_push(elem, true);
    }

    #[doc(hidden)]
    pub fn push_front_borrowed_splice_bench(&mut self, elem: &[u8]) {
        self.materialize_full()
            .push_front_borrowed_splice_bench(elem);
    }

    #[cfg(test)]
    fn push_front_reference_qj6jn(&mut self, elem: Vec<u8>) {
        self.materialize_full().push_front_reference_qj6jn(elem);
    }

    pub fn pop_front(&mut self) -> Option<Vec<u8>> {
        self.pop_front_with(|e| e.map(<[u8]>::to_vec))
    }

    pub fn pop_front_with<R>(&mut self, f: impl FnOnce(Option<&[u8]>) -> R) -> R {
        let mut became_empty = false;
        let out = match self.0.view_mut() {
            ListViewMut::Empty => return f(None),
            ListViewMut::Full(full) => return full.pop_front_with(f),
            ListViewMut::PackedSlab { header, data } => {
                let active_len = usize::from(header.byte_len);
                let Some((_, es, ee)) = packed_list_bounds(*header, &data[..active_len], 0) else {
                    return f(None);
                };
                let eb = list_lp_entry_bytes(&data[es..ee]);
                let out = f(Some(&data[es..ee]));
                data.copy_within(ee..active_len, 0);
                header.byte_len = (active_len - ee) as u16;
                header.count -= 1;
                if header.count == 0 {
                    became_empty = true;
                } else {
                    header.aux = u64::from(header.aux)
                        .saturating_sub(eb)
                        .max(LIST_LP_OVERHEAD) as u16;
                }
                out
            }
        };
        if became_empty {
            self.0 = Box::new(EmptySlab);
        }
        out
    }

    pub fn pop_back(&mut self) -> Option<Vec<u8>> {
        self.pop_back_with(|e| e.map(<[u8]>::to_vec))
    }

    pub fn pop_back_with<R>(&mut self, f: impl FnOnce(Option<&[u8]>) -> R) -> R {
        let mut became_empty = false;
        let out = match self.0.view_mut() {
            ListViewMut::Empty => return f(None),
            ListViewMut::Full(full) => return full.pop_back_with(f),
            ListViewMut::PackedSlab { header, data } => {
                if header.count == 0 {
                    return f(None);
                }
                let active_len = usize::from(header.byte_len);
                let last_idx = usize::from(header.count) - 1;
                let Some((rs, es, ee)) = packed_list_bounds(*header, &data[..active_len], last_idx)
                else {
                    return f(None);
                };
                let eb = list_lp_entry_bytes(&data[es..ee]);
                let out = f(Some(&data[es..ee]));
                header.byte_len = rs as u16;
                header.count -= 1;
                if header.count == 0 {
                    became_empty = true;
                } else {
                    header.aux = u64::from(header.aux)
                        .saturating_sub(eb)
                        .max(LIST_LP_OVERHEAD) as u16;
                }
                out
            }
        };
        if became_empty {
            self.0 = Box::new(EmptySlab);
        }
        out
    }

    pub fn pop_front_n(&mut self, count: usize) -> Vec<Vec<u8>> {
        let mut out = Vec::with_capacity(count.min(self.len()));
        self.pop_front_n_with(count, |e| out.push(e.to_vec()));
        out
    }

    pub fn pop_front_n_with(&mut self, count: usize, mut on_elem: impl FnMut(&[u8])) -> usize {
        if let ListViewMut::Full(full) = self.0.view_mut() {
            return full.pop_front_n_with(count, on_elem);
        }
        let mut became_empty = false;
        let popped = match self.0.view_mut() {
            ListViewMut::Empty => 0,
            ListViewMut::Full(_) => unreachable!(),
            ListViewMut::PackedSlab { header, data } => {
                let n = count.min(usize::from(header.count));
                if n == 0 {
                    return 0;
                }
                let active_len = usize::from(header.byte_len);
                let mut pos = 0_usize;
                let mut removed_lp = 0_u64;
                if header.arg0 != PACKED_VARINT_MODE {
                    let flen = usize::from(header.arg0);
                    for _ in 0..n {
                        let elem = &data[pos..pos + flen];
                        removed_lp += list_lp_entry_bytes(elem);
                        on_elem(elem);
                        pos += flen;
                    }
                } else {
                    for _ in 0..n {
                        let (elen, es) = read_varint(&data[..active_len], pos);
                        let ee = es + elen;
                        let elem = &data[es..ee];
                        removed_lp += list_lp_entry_bytes(elem);
                        on_elem(elem);
                        pos = ee;
                    }
                }
                data.copy_within(pos..active_len, 0);
                header.byte_len = (active_len - pos) as u16;
                header.count -= n as u16;
                if header.count == 0 {
                    became_empty = true;
                } else {
                    header.aux = u64::from(header.aux)
                        .saturating_sub(removed_lp)
                        .max(LIST_LP_OVERHEAD) as u16;
                }
                n
            }
        };
        if became_empty {
            self.0 = Box::new(EmptySlab);
        }
        popped
    }

    pub fn pop_back_n(&mut self, count: usize) -> Vec<Vec<u8>> {
        let mut out = Vec::with_capacity(count.min(self.len()));
        self.pop_back_n_with(count, |e| out.push(e.to_vec()));
        out
    }

    pub fn pop_back_n_with(&mut self, count: usize, mut on_elem: impl FnMut(&[u8])) -> usize {
        if let ListViewMut::Full(full) = self.0.view_mut() {
            return full.pop_back_n_with(count, on_elem);
        }
        let mut became_empty = false;
        let popped = match self.0.view_mut() {
            ListViewMut::Empty => 0,
            ListViewMut::Full(_) => unreachable!(),
            ListViewMut::PackedSlab { header, data } => {
                let total = usize::from(header.count);
                let n = count.min(total);
                if n == 0 {
                    return 0;
                }
                let keep = total - n;
                let active_len = usize::from(header.byte_len);
                let mut removed_lp = 0_u64;
                let cut = if header.arg0 != PACKED_VARINT_MODE {
                    let flen = usize::from(header.arg0);
                    for i in (keep..total).rev() {
                        let elem = &data[i * flen..(i + 1) * flen];
                        removed_lp += list_lp_entry_bytes(elem);
                        on_elem(elem);
                    }
                    keep * flen
                } else {
                    let mut pos = 0_usize;
                    for _ in 0..keep {
                        let (elen, es) = read_varint(&data[..active_len], pos);
                        pos = es + elen;
                    }
                    let cut = pos;
                    let mut spans = Vec::with_capacity(n);
                    while pos < active_len {
                        let (elen, es) = read_varint(&data[..active_len], pos);
                        let ee = es + elen;
                        spans.push((es, ee));
                        pos = ee;
                    }
                    for (es, ee) in spans.into_iter().rev() {
                        let elem = &data[es..ee];
                        removed_lp += list_lp_entry_bytes(elem);
                        on_elem(elem);
                    }
                    cut
                };
                header.byte_len = cut as u16;
                header.count = keep as u16;
                if keep == 0 {
                    became_empty = true;
                } else {
                    header.aux = u64::from(header.aux)
                        .saturating_sub(removed_lp)
                        .max(LIST_LP_OVERHEAD) as u16;
                }
                n
            }
        };
        if became_empty {
            self.0 = Box::new(EmptySlab);
        }
        popped
    }

    pub fn set(&mut self, idx: usize, elem: Vec<u8>) -> bool {
        self.set_slice(idx, &elem)
    }

    pub fn set_slice(&mut self, idx: usize, elem: &[u8]) -> bool {
        if let ListViewMut::Full(f) = self.0.view_mut() {
            return f.set_slice(idx, elem);
        }
        if idx >= self.len() {
            return false;
        }
        // Fast in-place overwrite when fixed-width element length matches!
        if let ListViewMut::PackedSlab { header, data } = self.0.view_mut()
            && header.arg0 != PACKED_VARINT_MODE
            && elem.len() == usize::from(header.arg0)
        {
            let flen = usize::from(header.arg0);
            let start = idx * flen;
            let old_eb = list_lp_entry_bytes(&data[start..start + flen]);
            let new_eb = list_lp_entry_bytes(elem);
            let new_lp = (u64::from(header.aux) - old_eb) + new_eb;
            if new_lp <= u64::from(u16::MAX) {
                data[start..start + flen].copy_from_slice(elem);
                header.aux = new_lp as u16;
                return true;
            }
        }
        self.materialize_full().set_slice(idx, elem)
    }

    pub fn insert(&mut self, idx: usize, elem: Vec<u8>) {
        self.materialize_full().insert(idx, elem);
    }

    pub fn insert_slice(&mut self, idx: usize, elem: &[u8]) {
        self.materialize_full().insert_slice(idx, elem);
    }

    pub fn remove(&mut self, idx: usize) -> Option<Vec<u8>> {
        self.materialize_full().remove(idx)
    }

    pub fn retain(&mut self, keep: impl FnMut(&[u8]) -> bool) {
        self.materialize_full().retain(keep);
    }

    pub fn clear(&mut self) {
        self.0 = Box::new(EmptySlab);
    }

    #[cfg(test)]
    pub(crate) fn from_restored_quicklist2_nodes(nodes: Vec<RestoredListNode>) -> Self {
        Self(Box::new(ListValueFull::from_restored_quicklist2_nodes(
            nodes,
        )))
    }

    pub(crate) fn from_restored_quicklist2_nodes_with_compress(
        nodes: Vec<RestoredListNode>,
        fill: i64,
        compress_depth: u32,
    ) -> Self {
        Self(Box::new(
            ListValueFull::from_restored_quicklist2_nodes_with_compress(
                nodes,
                fill,
                compress_depth,
            ),
        ))
    }

    pub(crate) fn for_each_borrowed<'a>(&'a self, mut f: impl FnMut(&'a [u8])) {
        match self.0.view() {
            ListView::Empty => {}
            ListView::Packed { header, data } => {
                for elem in packed_list_iter(header, data) {
                    f(elem);
                }
            }
            ListView::Full(full) => full.for_each_borrowed(f),
        }
    }

    pub(crate) fn retained_listpack_chunks(&self) -> Option<Vec<RetainedListpackChunk<'_>>> {
        match self.0.view() {
            ListView::Full(f) => f.retained_listpack_chunks(),
            ListView::Empty | ListView::Packed { .. } => None,
        }
    }

    pub(crate) fn quicklist_packed_nodes(&self, fill: i64) -> Option<Vec<QuicklistPackedNode<'_>>> {
        match self.0.view() {
            ListView::Full(f) => f.quicklist_packed_nodes(fill),
            ListView::Empty | ListView::Packed { .. } => None,
        }
    }

    #[must_use]
    pub fn quicklist_packed_node_blobs(&self, fill: i64) -> Option<Vec<Vec<u8>>> {
        match self.0.view() {
            ListView::Full(f) => f.quicklist_packed_node_blobs(fill),
            ListView::Empty | ListView::Packed { .. } => None,
        }
    }

    #[must_use]
    pub fn quicklist_packed_node_cows(&self, fill: i64) -> Option<Vec<Cow<'_, [u8]>>> {
        match self.0.view() {
            ListView::Full(f) => f.quicklist_packed_node_cows(fill),
            ListView::Empty | ListView::Packed { .. } => None,
        }
    }

    #[must_use]
    pub fn iter(&self) -> ListValueIter<'_> {
        match self.0.view() {
            ListView::Empty => ListValueIter::Packed(PackedListIter {
                buf: &[],
                pos: 0,
                remaining: 0,
                fixed_elem_len: PACKED_VARINT_MODE,
            }),
            ListView::Packed { header, data } => {
                ListValueIter::Packed(packed_list_iter(header, data))
            }
            ListView::Full(f) => f.iter(),
        }
    }

    pub fn iter_from(&self, start: usize) -> ListValueIter<'_> {
        match self.0.view() {
            ListView::Empty => ListValueIter::Packed(PackedListIter {
                buf: &[],
                pos: 0,
                remaining: 0,
                fixed_elem_len: PACKED_VARINT_MODE,
            }),
            ListView::Packed { header, data } => {
                ListValueIter::Packed(packed_list_iter_from(header, data, start))
            }
            ListView::Full(f) => f.iter_from(start),
        }
    }

    pub fn iter_rev(&self) -> ListValueRevIter<'_> {
        match self.0.view() {
            ListView::Empty => ListValueRevIter::Packed(Vec::new().into_iter().rev()),
            ListView::Packed { header, data } => ListValueRevIter::Packed(
                packed_list_iter(header, data)
                    .collect::<Vec<&[u8]>>()
                    .into_iter()
                    .rev(),
            ),
            ListView::Full(f) => f.iter_rev(),
        }
    }
}

impl From<VecDeque<Vec<u8>>> for ListValue {
    fn from(d: VecDeque<Vec<u8>>) -> Self {
        let slices: Vec<&[u8]> = d.iter().map(Vec::as_slice).collect();
        if let Some((list, _)) = ListValue::try_from_packed_slice(&slices, -2, false) {
            return list;
        }
        let repr = if d.len() > PACKED_MAX_ENTRIES || d.iter().any(|e| e.len() > PACKED_MAX_VALUE) {
            ListRepr::Deque(Arc::new(ChunkedList::from(d)))
        } else {
            let mut p = PackedList::new();
            for e in &d {
                p.push_back(e);
            }
            ListRepr::Packed(p)
        };
        let mut list = ListValueFull {
            repr_state: ListReprState::Ready(repr),
            lp_bytes: LIST_LP_OVERHEAD,
            forced_quicklist: false,
            fill: -2,
            compress_depth: 0,
            decided_by_write: false,
        };
        list.rebuild_growth_state();
        Self(Box::new(list))
    }
}

impl FromIterator<Vec<u8>> for ListValue {
    fn from_iter<I: IntoIterator<Item = Vec<u8>>>(iter: I) -> Self {
        let mut l = ListValue::default();
        for e in iter {
            l.push_back(e);
        }
        l
    }
}

/// Set-style equality is order-sensitive for lists (matches `VecDeque` eq).
impl PartialEq for ListValue {
    fn eq(&self, other: &Self) -> bool {
        self.len() == other.len() && self.iter().eq(other.iter())
    }
}
impl Eq for ListValue {}

/// Borrowing iterator over list elements, front to back.
pub enum ListValueIter<'a> {
    Packed(PackedListIter<'a>),
    Deque(ChunkedListIter<'a>),
}

impl<'a> Iterator for ListValueIter<'a> {
    type Item = &'a [u8];
    // (frankenredis-qj6jn) `#[inline]`: this forwarder is called ONCE PER ELEMENT by every
    // borrowed list read, and out of line it was its own callgrind frame. Profiled on
    // `LRANGE 0 -1` over a 300-element RESTORED list, the two layers cost 27.20 and 26.08
    // instructions per element -- 53 between them, against an `encode_bulk_string_slice` that
    // costs 58, for what is a match and a tail call. The layering is worth keeping (it is what
    // lets a retained listpack chunk hand out borrowed spans); the CALLS are not.
    #[inline]
    fn next(&mut self) -> Option<&'a [u8]> {
        match self {
            ListValueIter::Packed(it) => it.next(),
            ListValueIter::Deque(it) => it.next(),
        }
    }
}

// ───────────────────────── packed sorted set (for small zsets) ──────────────

/// Redis treats `+0.0` and `-0.0` as the same score (zslParseRange / score
/// comparisons). Mirror `Store::canonicalize_zero_score`.
pub(crate) fn canon_zero(score: f64) -> f64 {
    if score == 0.0 { 0.0 } else { score }
}

/// Total order on `(score, member)` matching `ScoreMember`'s `Ord`: by
/// canonical score (`total_cmp`), then member bytes ascending. A `PackedZSet`
/// kept in this order iterates identically to the `SortedSet.ordered` BTreeMap,
/// so ZRANGE/ZRANK output is byte-for-byte unchanged.
pub(crate) fn zset_cmp(
    score_a: f64,
    member_a: &[u8],
    score_b: f64,
    member_b: &[u8],
) -> std::cmp::Ordering {
    canon_zero(score_a)
        .total_cmp(&canon_zero(score_b))
        .then_with(|| member_a.cmp(member_b))
}

/// Packed sorted set for SMALL zsets: a sequence of `[vint mlen][member][f64
/// score, 8 LE bytes]` records kept in `(score, member)` sorted order, one
/// allocation instead of a `BTreeMap` + member `HashMap` (+ lazy rank treap).
/// All zset reads (ZRANGE/ZRANK/ZSCORE/ZRANGEBYSCORE) become an O(n) walk of a
/// cache-resident buffer — the right trade below the zset-max-listpack threshold
/// and matching redis's listpack zset node. (frankenredis-9mh3o step 5)
///
/// Packed sorted-set storage for SMALL zsets: `(member, score)` records sorted
/// by Redis zset order in one contiguous buffer, promoting to the full
/// hash-map/tree representation when thresholds are crossed.
#[derive(Clone, Debug, Default)]
pub struct PackedZSet {
    buf: Vec<u8>,
    len: usize,
    max_member_len: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PackedZSetInsertResult {
    Added,
    Updated,
    Unchanged,
}

/// Compact variable-width canonical score encoding for `PackedZSet` records:
/// - `0x00..=0x7F` (1 byte): exact integer score `0.0..=127.0`
/// - `0x80..=0xBF` + 1 byte (2 bytes): signed 14-bit exact integer `-8192..=8191`
/// - `0xC0` + 4-byte LE `i32` (5 bytes): exact 32-bit integer `-2^31..=2^31-1`
/// - `0xC1` + 8-byte LE `f64` (9 bytes): arbitrary finite/infinite canonical `f64`
///
/// Every input is canonicalized via `canon_zero(score)` (`-0.0 -> +0.0`), and an
/// integer encoding is only emitted when the integer round-trips losslessly to
/// the exact same IEEE-754 bit pattern.
#[inline(always)]
pub(crate) fn packed_score_encoded_len(score: f64) -> usize {
    let score = canon_zero(score);
    if score.is_finite() && score.trunc() == score {
        if (0.0..=127.0).contains(&score) {
            return 1;
        }
        if (-8192.0..=8191.0).contains(&score) {
            return 2;
        }
        if (-2_147_483_648.0..=2_147_483_647.0).contains(&score) {
            return 5;
        }
    }
    9
}

#[inline(always)]
pub(crate) fn encode_packed_score_array(score: f64) -> ([u8; 9], usize) {
    let score = canon_zero(score);
    let mut out = [0u8; 9];
    if score.is_finite() && score.trunc() == score {
        if (0.0..=127.0).contains(&score) {
            out[0] = score as u8;
            return (out, 1);
        }
        if (-8192.0..=8191.0).contains(&score) {
            let biased = ((score as i32) + 8192) as u16;
            out[0] = 0x80 | ((biased >> 8) as u8);
            out[1] = (biased & 0xFF) as u8;
            return (out, 2);
        }
        if (-2_147_483_648.0..=2_147_483_647.0).contains(&score) {
            let n = score as i32;
            out[0] = 0xC0;
            out[1..5].copy_from_slice(&n.to_le_bytes());
            return (out, 5);
        }
    }
    out[0] = 0xC1;
    out[1..9].copy_from_slice(&score.to_le_bytes());
    (out, 9)
}

#[inline(always)]
fn push_packed_score(buf: &mut Vec<u8>, score: f64) {
    let (bytes, len) = encode_packed_score_array(score);
    buf.extend_from_slice(&bytes[..len]);
}

#[inline(always)]
pub(crate) fn packed_score_len_at(buf: &[u8], pos: usize) -> usize {
    let tag = buf[pos];
    if tag < 0x80 {
        1
    } else if tag < 0xC0 {
        2
    } else if tag == 0xC0 {
        5
    } else {
        9
    }
}

#[inline(always)]
pub(crate) fn decode_packed_score_at(buf: &[u8], pos: usize) -> (f64, usize) {
    let tag = buf[pos];
    if tag < 0x80 {
        (f64::from(tag), 1)
    } else if tag < 0xC0 {
        let biased = (u16::from(tag & 0x3F) << 8) | u16::from(buf[pos + 1]);
        (f64::from(i32::from(biased) - 8192), 2)
    } else if tag == 0xC0 {
        let n = i32::from_le_bytes([buf[pos + 1], buf[pos + 2], buf[pos + 3], buf[pos + 4]]);
        (f64::from(n), 5)
    } else {
        let score = f64::from_le_bytes([
            buf[pos + 1],
            buf[pos + 2],
            buf[pos + 3],
            buf[pos + 4],
            buf[pos + 5],
            buf[pos + 6],
            buf[pos + 7],
            buf[pos + 8],
        ]);
        (score, 9)
    }
}

#[allow(dead_code)]
impl PackedZSet {
    #[must_use]
    pub fn new() -> Self {
        Self {
            buf: Vec::new(),
            len: 0,
            max_member_len: 0,
        }
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.len
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    #[must_use]
    pub(crate) fn inner_heap_bytes(&self) -> usize {
        mimalloc_size_class(self.buf.capacity())
    }

    #[must_use]
    pub fn byte_len(&self) -> usize {
        self.buf.len()
    }

    /// Sound upper bound on the byte length of any member currently in the packed zset.
    #[inline]
    #[must_use]
    pub fn max_member_len_upper_bound(&self) -> usize {
        self.max_member_len
    }

    /// Whether any member currently in the packed zset has byte length strictly greater than `limit`.
    #[inline]
    #[must_use]
    pub fn has_member_longer_than(&self, limit: usize) -> bool {
        if self.max_member_len <= limit {
            return false;
        }
        let mut pos = 0;
        while pos < self.buf.len() {
            let (mlen, m_start) = read_varint(&self.buf, pos);
            if mlen > limit {
                return true;
            }
            let m_end = m_start + mlen;
            pos = m_end + packed_score_len_at(&self.buf, m_end);
        }
        false
    }

    /// Build a packed zset from already de-duplicated `(member, score)` pairs.
    /// The output buffer is encoded once in final sorted order; this is the
    /// bulk-construction path for a missing-key `ZADD`.
    #[must_use]
    pub fn from_unique_pairs(mut pairs: Vec<(Vec<u8>, f64)>) -> Self {
        // (BlackThrush 2026-08-26) VALIDATE BEFORE SORTING, which is what the
        // borrowed twin below has always done and this one never did.
        // `from_sorted_unique_pairs_borrowed`'s own doc says it: "RDB zset
        // listpacks are emitted in this order; validating it before calling this
        // constructor avoids a second O(n log n) sort during RESTORE." RESTORE got
        // that check; the RDB-FILE loader, which reaches this owned twin, kept
        // sorting input Redis had already written in score order. Measured at
        // 243,400 instructions per 200-key DEBUG RELOAD in the sort frame alone.
        //
        // Byte-identical: an already-ordered input produces the same buffer whether
        // or not it is sorted again, and an out-of-order one still gets sorted.
        if !Self::owned_pairs_are_sorted(&pairs) {
            pairs.sort_unstable_by(|(am, ascore), (bm, bscore)| zset_cmp(*ascore, am, *bscore, bm));
        }
        let cap = pairs
            .iter()
            .map(|(member, score)| {
                member
                    .len()
                    .saturating_add(varint_len(member.len()))
                    .saturating_add(packed_score_encoded_len(*score))
            })
            .sum();
        let mut zset = Self {
            buf: Vec::with_capacity(cap),
            len: 0,
            max_member_len: 0,
        };
        for (member, score) in pairs {
            write_varint(&mut zset.buf, member.len());
            zset.buf.extend_from_slice(&member);
            push_packed_score(&mut zset.buf, score);
            zset.len += 1;
            zset.max_member_len = zset.max_member_len.max(member.len());
        }
        zset
    }

    /// Borrowed-input twin of [`Self::from_unique_pairs`] for RESTORE/RDB listpack
    /// decode. The packed representation owns one contiguous buffer either way,
    /// so borrowed inputs let the caller skip transient per-member `Vec<u8>`
    /// allocations and copy each member directly into the final packed buffer.
    /// Owned-input twin of [`Self::borrowed_pairs_are_sorted`]. Same predicate,
    /// same canonical `(score, member)` order; only the pair type differs.
    #[must_use]
    fn owned_pairs_are_sorted(pairs: &[(Vec<u8>, f64)]) -> bool {
        pairs
            .windows(2)
            .all(|pair| !zset_cmp(pair[1].1, &pair[1].0, pair[0].1, &pair[0].0).is_lt())
    }

    #[must_use]
    pub fn from_unique_pairs_borrowed(mut pairs: Vec<(&[u8], f64)>) -> Self {
        Self::from_unique_slice_borrowed(&mut pairs)
    }

    #[must_use]
    pub fn from_unique_slice_borrowed(pairs: &mut [(&[u8], f64)]) -> Self {
        if !Self::borrowed_pairs_are_sorted(pairs) {
            pairs.sort_unstable_by(|(am, ascore), (bm, bscore)| zset_cmp(*ascore, am, *bscore, bm));
        }
        Self::from_sorted_unique_slice_borrowed(pairs)
    }

    /// Build directly from pairs already known to be in Redis `(score, member)`
    /// order. RDB zset listpacks are emitted in this order; validating it before
    /// calling this constructor avoids a second `O(n log n)` sort during RESTORE.
    #[must_use]
    pub(crate) fn from_sorted_unique_pairs_borrowed(pairs: Vec<(&[u8], f64)>) -> Self {
        Self::from_sorted_unique_slice_borrowed(&pairs)
    }

    #[must_use]
    pub(crate) fn from_sorted_unique_slice_borrowed(pairs: &[(&[u8], f64)]) -> Self {
        let cap = pairs
            .iter()
            .map(|(member, score)| {
                member
                    .len()
                    .saturating_add(varint_len(member.len()))
                    .saturating_add(packed_score_encoded_len(*score))
            })
            .sum();
        let mut zset = Self {
            buf: Vec::with_capacity(cap),
            len: 0,
            max_member_len: 0,
        };
        for &(member, score) in pairs {
            write_varint(&mut zset.buf, member.len());
            zset.buf.extend_from_slice(member);
            push_packed_score(&mut zset.buf, score);
            zset.len += 1;
            zset.max_member_len = zset.max_member_len.max(member.len());
        }
        zset
    }

    /// Whether pairs are already in the canonical zset order required by the
    /// packed representation. Callers still own duplicate validation: equal
    /// adjacent pairs are not a duplicate member unless their member bytes are
    /// equal, and non-adjacent duplicate members remain possible.
    #[must_use]
    pub(crate) fn borrowed_pairs_are_sorted(pairs: &[(&[u8], f64)]) -> bool {
        pairs
            .windows(2)
            .all(|pair| !zset_cmp(pair[1].1, pair[1].0, pair[0].1, pair[0].0).is_lt())
    }

    #[must_use]
    pub fn from_single(member: Vec<u8>, score: f64) -> Self {
        Self::from_single_slice(&member, score)
    }

    #[must_use]
    pub fn from_single_slice(member: &[u8], score: f64) -> Self {
        let (sbuf, slen) = encode_packed_score_array(score);
        let mut zset = Self {
            buf: Vec::with_capacity(
                member
                    .len()
                    .saturating_add(varint_len(member.len()))
                    .saturating_add(slen),
            ),
            len: 1,
            max_member_len: member.len(),
        };
        write_varint(&mut zset.buf, member.len());
        zset.buf.extend_from_slice(member);
        zset.buf.extend_from_slice(&sbuf[..slen]);
        zset
    }

    /// Decode the record starting at `pos`: `(member, score, record_end)`.
    // (BlackThrush 2026-08-26) `#[inline(always)]`, not `#[inline]`: once per
    // ELEMENT on the RDB path; the plain hint is declined at this body size
    // (9d7be9b44).
    #[inline(always)]
    fn record_at(&self, pos: usize) -> (&[u8], f64, usize) {
        let (mlen, m_start) = read_varint(&self.buf, pos);
        let m_end = m_start + mlen;
        let (score, slen) = decode_packed_score_at(&self.buf, m_end);
        (&self.buf[m_start..m_end], score, m_end + slen)
    }

    /// `(record_start, record_end, score)` for `member`, or None. Decodes the score
    /// ONLY for the matching record; non-matching records skip past member + compact score tag.
    fn locate(&self, member: &[u8]) -> Option<(usize, usize, f64)> {
        let mut pos = 0;
        while pos < self.buf.len() {
            let (mlen, m_start) = read_varint(&self.buf, pos);
            let m_end = m_start + mlen;
            let slen = packed_score_len_at(&self.buf, m_end);
            let end = m_end + slen;
            if self.buf[m_start..m_end] == *member {
                let (score, _) = decode_packed_score_at(&self.buf, m_end);
                return Some((pos, end, score));
            }
            pos = end;
        }
        None
    }

    fn encode(member: &[u8], score: f64) -> Vec<u8> {
        let (sbuf, slen) = encode_packed_score_array(score);
        let mut out = Vec::with_capacity(member.len() + varint_len(member.len()) + slen);
        write_varint(&mut out, member.len());
        out.extend_from_slice(member);
        out.extend_from_slice(&sbuf[..slen]);
        out
    }

    /// Byte offset where a `(score, member)` record belongs to keep sort order.
    fn insert_offset(&self, member: &[u8], score: f64) -> usize {
        let mut pos = 0;
        while pos < self.buf.len() {
            let (m, s, end) = self.record_at(pos);
            if zset_cmp(score, member, s, m) == std::cmp::Ordering::Less {
                return pos;
            }
            pos = end;
        }
        self.buf.len()
    }

    #[must_use]
    pub fn get_score(&self, member: &[u8]) -> Option<f64> {
        self.locate(member).map(|(_, _, s)| s)
    }

    #[must_use]
    pub fn contains(&self, member: &[u8]) -> bool {
        self.locate(member).is_some()
    }

    /// ZADD a single member; returns true if it was newly added (false = score
    /// updated). Re-positions the member to keep `(score, member)` order.
    pub fn insert(&mut self, member: &[u8], score: f64) -> bool {
        matches!(
            self.insert_result(member, score),
            PackedZSetInsertResult::Added
        )
    }

    pub fn insert_result(&mut self, member: &[u8], score: f64) -> PackedZSetInsertResult {
        let score = canon_zero(score);
        let (sbuf, slen) = encode_packed_score_array(score);
        let (vbuf, vlen) = encode_varint_array(member.len());
        let new_rec_len = vlen + member.len() + slen;
        if let Some((rs, re, old_score)) = self.locate(member) {
            if old_score.total_cmp(&score).is_eq() {
                return PackedZSetInsertResult::Unchanged;
            }
            let target_off = self.insert_offset(member, score);
            let old_rec_len = re - rs;
            if target_off == rs || target_off == re {
                let score_start = rs + vlen + member.len();
                let old_slen = re - score_start;
                if slen == old_slen {
                    self.buf[score_start..re].copy_from_slice(&sbuf[..slen]);
                } else if slen > old_slen {
                    let grow = slen - old_slen;
                    let old_len = self.buf.len();
                    self.buf.resize(old_len + grow, 0);
                    self.buf.copy_within(re..old_len, re + grow);
                    self.buf[score_start..score_start + slen].copy_from_slice(&sbuf[..slen]);
                } else {
                    let shrink = old_slen - slen;
                    let old_len = self.buf.len();
                    self.buf[score_start..score_start + slen].copy_from_slice(&sbuf[..slen]);
                    self.buf.copy_within(re..old_len, score_start + slen);
                    self.buf.truncate(old_len - shrink);
                }
                return PackedZSetInsertResult::Updated;
            }
            let write_at = |buf: &mut [u8], at: usize| {
                buf[at..at + vlen].copy_from_slice(&vbuf[..vlen]);
                buf[at + vlen..at + vlen + member.len()].copy_from_slice(member);
                buf[at + vlen + member.len()..at + new_rec_len].copy_from_slice(&sbuf[..slen]);
            };
            if target_off < rs {
                if new_rec_len == old_rec_len {
                    self.buf
                        .copy_within(target_off..rs, target_off + new_rec_len);
                } else if new_rec_len > old_rec_len {
                    let grow = new_rec_len - old_rec_len;
                    let old_len = self.buf.len();
                    self.buf.resize(old_len + grow, 0);
                    self.buf.copy_within(re..old_len, re + grow);
                    self.buf
                        .copy_within(target_off..rs, target_off + new_rec_len);
                } else {
                    let shrink = old_rec_len - new_rec_len;
                    let old_len = self.buf.len();
                    self.buf
                        .copy_within(target_off..rs, target_off + new_rec_len);
                    self.buf.copy_within(re..old_len, re - shrink);
                    self.buf.truncate(old_len - shrink);
                }
                write_at(&mut self.buf, target_off);
            } else {
                let middle_len = target_off - re;
                let dest = rs + middle_len;
                if new_rec_len == old_rec_len {
                    self.buf.copy_within(re..target_off, rs);
                    write_at(&mut self.buf, dest);
                } else if new_rec_len > old_rec_len {
                    let grow = new_rec_len - old_rec_len;
                    let old_len = self.buf.len();
                    self.buf.resize(old_len + grow, 0);
                    self.buf.copy_within(target_off..old_len, target_off + grow);
                    self.buf.copy_within(re..target_off, rs);
                    write_at(&mut self.buf, dest);
                } else {
                    let shrink = old_rec_len - new_rec_len;
                    let old_len = self.buf.len();
                    self.buf.copy_within(re..target_off, rs);
                    write_at(&mut self.buf, dest);
                    self.buf
                        .copy_within(target_off..old_len, target_off - shrink);
                    self.buf.truncate(old_len - shrink);
                }
            }
            return PackedZSetInsertResult::Updated;
        }
        let off = self.insert_offset(member, score);
        let old_len = self.buf.len();
        if off == old_len {
            self.buf.reserve(new_rec_len);
            self.buf.extend_from_slice(&vbuf[..vlen]);
            self.buf.extend_from_slice(member);
            self.buf.extend_from_slice(&sbuf[..slen]);
        } else {
            self.buf.resize(old_len + new_rec_len, 0);
            self.buf.copy_within(off..old_len, off + new_rec_len);
            self.buf[off..off + vlen].copy_from_slice(&vbuf[..vlen]);
            self.buf[off + vlen..off + vlen + member.len()].copy_from_slice(member);
            self.buf[off + vlen + member.len()..off + new_rec_len].copy_from_slice(&sbuf[..slen]);
        }
        self.len += 1;
        self.max_member_len = self.max_member_len.max(member.len());
        PackedZSetInsertResult::Added
    }

    /// ZREM a member; returns true if it was present.
    pub fn remove(&mut self, member: &[u8]) -> bool {
        if let Some((rs, re, _)) = self.locate(member) {
            self.buf.drain(rs..re);
            self.len -= 1;
            if self.len == 0 {
                self.max_member_len = 0;
            }
            true
        } else {
            false
        }
    }

    /// (cc_fr) Remove the `count` members at ascending ranks `[s_idx, s_idx+count)` in ONE drain,
    /// returning the number removed. The zset is stored in `(score, member)` rank order, so a rank
    /// range is a CONTIGUOUS byte span — this is O(len) (scan to the span, one shift) vs count× the
    /// O(len) `remove(member)` the generic path does (O(count·len)). No member decode/alloc (only the
    /// count is needed by ZREMRANGEBY{RANK,SCORE,LEX}). Byte-identical residual to count `remove`s of
    /// the same ascending slice.
    pub fn drain_rank_range(&mut self, s_idx: usize, count: usize) -> usize {
        if s_idx >= self.len || count == 0 {
            return 0;
        }
        let remove = count.min(self.len - s_idx);
        let mut pos = 0;
        for _ in 0..s_idx {
            let (mlen, m_start) = read_varint(&self.buf, pos);
            let m_end = m_start + mlen;
            pos = m_end + packed_score_len_at(&self.buf, m_end);
        }
        let start_off = pos;
        for _ in 0..remove {
            let (mlen, m_start) = read_varint(&self.buf, pos);
            let m_end = m_start + mlen;
            pos = m_end + packed_score_len_at(&self.buf, m_end);
        }
        self.buf.drain(start_off..pos);
        self.len -= remove;
        if self.len == 0 {
            self.max_member_len = 0;
        }
        remove
    }

    /// (cc_fr) ZPOPMIN count: remove and return the `count.min(len)` lowest `(member, score)` in
    /// ascending order (lowest first — matching repeated `pop_min`). The lowest ranks are the front
    /// records, so this collects them then drains the front span in ONE shift — O(len) vs count× the
    /// O(len) `pop_min` (each drains the front). Byte-identical to count `pop_min`s.
    pub fn pop_min_n(&mut self, count: usize) -> Vec<(Vec<u8>, f64)> {
        let n = count.min(self.len);
        let mut out = Vec::with_capacity(n);
        let mut pos = 0;
        for _ in 0..n {
            let (m, score, end) = self.record_at(pos);
            out.push((m.to_vec(), score));
            pos = end;
        }
        self.buf.drain(0..pos);
        self.len -= n;
        if self.len == 0 {
            self.max_member_len = 0;
        }
        out
    }

    pub fn pop_min_n_with(&mut self, count: usize, mut on_pair: impl FnMut(&[u8], f64)) -> usize {
        let n = count.min(self.len);
        let mut pos = 0;
        for _ in 0..n {
            let (m, score, end) = self.record_at(pos);
            on_pair(m, score);
            pos = end;
        }
        self.buf.drain(0..pos);
        self.len -= n;
        if self.len == 0 {
            self.max_member_len = 0;
        }
        n
    }

    /// (cc_fr) ZPOPMAX count: remove and return the `count.min(len)` highest `(member, score)` in
    /// DESCENDING order (highest first — matching repeated `pop_max`). The highest ranks are the tail
    /// records, so this scans once to the split, collects the tail, `truncate`s, and reverses — O(len)
    /// vs count× the O(len) `pop_max` (each front-scans to the last record). Byte-identical to count
    /// `pop_max`s.
    pub fn pop_max_n(&mut self, count: usize) -> Vec<(Vec<u8>, f64)> {
        let n = count.min(self.len);
        let keep = self.len - n;
        let mut pos = 0;
        for _ in 0..keep {
            let (mlen, m_start) = read_varint(&self.buf, pos);
            let m_end = m_start + mlen;
            pos = m_end + packed_score_len_at(&self.buf, m_end);
        }
        let start_off = pos;
        let mut out = Vec::with_capacity(n);
        for _ in 0..n {
            let (m, score, end) = self.record_at(pos);
            out.push((m.to_vec(), score));
            pos = end;
        }
        self.buf.truncate(start_off);
        self.len -= n;
        if self.len == 0 {
            self.max_member_len = 0;
        }
        out.reverse();
        out
    }

    pub fn pop_max_n_with(&mut self, count: usize, mut on_pair: impl FnMut(&[u8], f64)) -> usize {
        let n = count.min(self.len);
        let keep = self.len - n;
        let mut pos = 0;
        for _ in 0..keep {
            let (mlen, m_start) = read_varint(&self.buf, pos);
            let m_end = m_start + mlen;
            pos = m_end + packed_score_len_at(&self.buf, m_end);
        }
        let start_off = pos;
        if n <= 32 {
            let mut offsets = [0usize; 32];
            for slot in offsets.iter_mut().take(n) {
                *slot = pos;
                let (mlen, m_start) = read_varint(&self.buf, pos);
                let m_end = m_start + mlen;
                pos = m_end + packed_score_len_at(&self.buf, m_end);
            }
            for &off in offsets[..n].iter().rev() {
                let (m, score, _) = self.record_at(off);
                on_pair(m, score);
            }
        } else {
            let mut offsets = Vec::with_capacity(n);
            for _ in 0..n {
                offsets.push(pos);
                let (mlen, m_start) = read_varint(&self.buf, pos);
                let m_end = m_start + mlen;
                pos = m_end + packed_score_len_at(&self.buf, m_end);
            }
            for &off in offsets.iter().rev() {
                let (m, score, _) = self.record_at(off);
                on_pair(m, score);
            }
        }
        self.buf.truncate(start_off);
        self.len -= n;
        if self.len == 0 {
            self.max_member_len = 0;
        }
        n
    }

    /// 0-based rank of `member` in ascending `(score, member)` order (ZRANK).
    #[must_use]
    pub fn rank(&self, member: &[u8]) -> Option<usize> {
        self.rank_impl::<true>(member)
    }

    /// Shared candidate/reference body for same-binary proof. Plain rank only needs the member
    /// and record index, so production skips the fixed-width score bytes. `MEMBER_ONLY=false`
    /// retains the exact pre-change scan for the benchmark and differential test.
    #[cfg_attr(feature = "bench-reference", inline(never))]
    pub(crate) fn rank_impl<const MEMBER_ONLY: bool>(&self, member: &[u8]) -> Option<usize> {
        let mut pos = 0;
        let mut idx = 0;
        if !MEMBER_ONLY {
            while pos < self.buf.len() {
                let (decoded_member, _score, end) = self.record_at(pos);
                if decoded_member == member {
                    return Some(idx);
                }
                idx += 1;
                pos = end;
            }
            return None;
        }
        while pos < self.buf.len() {
            let (mlen, m_start) = read_varint(&self.buf, pos);
            let m_end = m_start + mlen;
            let end = m_end + packed_score_len_at(&self.buf, m_end);
            if self.buf[m_start..m_end] == *member {
                return Some(idx);
            }
            idx += 1;
            pos = end;
        }
        None
    }

    /// (CrimsonHawk) Rank + score in one scan for `ZRANK ... WITHSCORE` — the score is
    /// decoded only for the matching record, while returning it still avoids a second
    /// `get_score` pass.
    #[must_use]
    pub fn rank_with_score(&self, member: &[u8]) -> Option<(usize, f64)> {
        self.rank_with_score_impl::<true>(member)
    }

    /// Shared candidate/reference body for same-binary proof. Rank needs only each member until a
    /// match, so production skips every nonmatching score. `MEMBER_ONLY=false` retains
    /// the exact pre-change `record_at` traversal.
    #[cfg_attr(feature = "bench-reference", inline(never))]
    pub fn rank_with_score_impl<const MEMBER_ONLY: bool>(
        &self,
        member: &[u8],
    ) -> Option<(usize, f64)> {
        let mut pos = 0;
        let mut idx = 0;
        if !MEMBER_ONLY {
            while pos < self.buf.len() {
                let (decoded_member, score, end) = self.record_at(pos);
                if decoded_member == member {
                    return Some((idx, score));
                }
                idx += 1;
                pos = end;
            }
            return None;
        }
        while pos < self.buf.len() {
            let (mlen, m_start) = read_varint(&self.buf, pos);
            let m_end = m_start + mlen;
            let end = m_end + packed_score_len_at(&self.buf, m_end);
            if self.buf[m_start..m_end] == *member {
                let (score, _) = decode_packed_score_at(&self.buf, m_end);
                return Some((idx, score));
            }
            idx += 1;
            pos = end;
        }
        None
    }

    /// Iterate `(member, score)` in ascending `(score, member)` order.
    #[must_use]
    pub fn iter(&self) -> PackedZSetIter<'_> {
        PackedZSetIter {
            buf: &self.buf,
            pos: 0,
            remaining: self.len,
            fixed_elem_len: PACKED_VARINT_MODE,
        }
    }

    /// `(member, score)` pairs in DESCENDING order (mirrors SortedSet::iter_desc).
    pub fn iter_desc(&self) -> std::iter::Rev<std::vec::IntoIter<(&[u8], f64)>> {
        self.iter().collect::<Vec<_>>().into_iter().rev()
    }

    /// Borrow each `(member, score)` in the ascending rank window without materializing it.
    /// Records before `start_idx` contribute only their encoded member length: their scores are
    /// unobservable to the caller and need not be decoded.
    pub fn for_each_index_slice_asc(
        &self,
        start_idx: usize,
        count: usize,
        f: impl FnMut(&[u8], f64),
    ) {
        self.for_each_index_slice_asc_impl::<true>(start_idx, count, f);
    }

    /// Shared candidate/reference body for same-binary proof. `SKIP_SCORES=false` retains the
    /// exact prior `iter().skip().take()` traversal used by the zero-copy ZRANGE WITHSCORES path.
    #[cfg_attr(feature = "bench-reference", inline(never))]
    pub fn for_each_index_slice_asc_impl<const SKIP_SCORES: bool>(
        &self,
        start_idx: usize,
        count: usize,
        mut f: impl FnMut(&[u8], f64),
    ) {
        if !SKIP_SCORES {
            for (member, score) in self.iter().skip(start_idx).take(count) {
                f(member, score);
            }
            return;
        }
        if count == 0 || start_idx >= self.len {
            return;
        }
        let take = count.min(self.len - start_idx);
        let mut pos = 0;
        for _ in 0..start_idx {
            let (mlen, m_start) = read_varint(&self.buf, pos);
            let m_end = m_start + mlen;
            pos = m_end + packed_score_len_at(&self.buf, m_end);
        }
        for _ in 0..take {
            let (member, score, end) = self.record_at(pos);
            f(member, score);
            pos = end;
        }
    }

    /// Borrow each `(member, score)` in the descending rank window. Packed records are encoded
    /// ascending, so only the requested ascending-equivalent window is materialized before its
    /// borrowed pairs are visited in reverse order.
    pub fn for_each_index_slice_desc(
        &self,
        start_idx: usize,
        count: usize,
        f: impl FnMut(&[u8], f64),
    ) {
        self.for_each_index_slice_desc_impl::<true>(start_idx, count, f);
    }

    /// Shared candidate/reference body for same-binary proof. `WINDOW=false` retains the exact
    /// prior `iter_desc().skip().take()` traversal used by the zero-copy ZREVRANGE WITHSCORES path.
    #[cfg_attr(feature = "bench-reference", inline(never))]
    pub fn for_each_index_slice_desc_impl<const WINDOW: bool>(
        &self,
        start_idx: usize,
        count: usize,
        mut f: impl FnMut(&[u8], f64),
    ) {
        if !WINDOW {
            for (member, score) in self.iter_desc().skip(start_idx).take(count) {
                f(member, score);
            }
            return;
        }
        if count == 0 || start_idx >= self.len {
            return;
        }
        let take = count.min(self.len - start_idx);
        let asc_start = self.len - start_idx - take;
        let mut pos = 0;
        for _ in 0..asc_start {
            let (mlen, m_start) = read_varint(&self.buf, pos);
            let m_end = m_start + mlen;
            pos = m_end + packed_score_len_at(&self.buf, m_end);
        }
        let mut window = Vec::with_capacity(take);
        for _ in 0..take {
            let (member, score, end) = self.record_at(pos);
            window.push((member, score));
            pos = end;
        }
        for (member, score) in window.into_iter().rev() {
            f(member, score);
        }
    }

    /// `count` (member, score) pairs starting at ascending index `start_idx`.
    #[must_use]
    pub fn index_slice_asc(&self, start_idx: usize, count: usize) -> Vec<(Vec<u8>, f64)> {
        self.index_slice_asc_impl::<true>(start_idx, count)
    }

    /// Shared candidate/reference body for same-binary proof. Production walks discarded records
    /// by member length and fixed-width score bytes, then decodes only the requested window;
    /// `SKIP_SCORES=false` retains the exact pre-change iterator chain.
    #[cfg_attr(feature = "bench-reference", inline(never))]
    pub fn index_slice_asc_impl<const SKIP_SCORES: bool>(
        &self,
        start_idx: usize,
        count: usize,
    ) -> Vec<(Vec<u8>, f64)> {
        if !SKIP_SCORES {
            return self
                .iter()
                .skip(start_idx)
                .take(count)
                .map(|(m, s)| (m.to_vec(), s))
                .collect();
        }
        if count == 0 || start_idx >= self.len {
            return Vec::new();
        }
        let take = count.min(self.len - start_idx);
        let mut pos = 0;
        for _ in 0..start_idx {
            let (mlen, m_start) = read_varint(&self.buf, pos);
            let m_end = m_start + mlen;
            pos = m_end + packed_score_len_at(&self.buf, m_end);
        }
        let mut out = Vec::new();
        for _ in 0..take {
            let (member, score, end) = self.record_at(pos);
            out.push((member.to_vec(), score));
            pos = end;
        }
        out
    }

    /// `count` (member, score) pairs starting at descending index `start_idx`
    /// (0 = highest), in descending order.
    #[must_use]
    pub fn index_slice_desc(&self, start_idx: usize, count: usize) -> Vec<(Vec<u8>, f64)> {
        self.index_slice_desc_impl::<true>(start_idx, count)
    }

    /// Shared candidate/reference body for same-binary proof. Production maps the requested
    /// descending ranks to one ascending packed window and reverses only that result; the
    /// `DIRECT=false` arm retains the exact pre-change full materialization.
    #[cfg_attr(feature = "bench-reference", inline(never))]
    pub fn index_slice_desc_impl<const DIRECT: bool>(
        &self,
        start_idx: usize,
        count: usize,
    ) -> Vec<(Vec<u8>, f64)> {
        if !DIRECT {
            return self
                .iter_desc()
                .skip(start_idx)
                .take(count)
                .map(|(m, s)| (m.to_vec(), s))
                .collect();
        }
        if count == 0 || start_idx >= self.len {
            return Vec::new();
        }
        let take = count.min(self.len - start_idx);
        let asc_start = self.len - start_idx - take;
        let mut out = self.index_slice_asc(asc_start, take);
        out.reverse();
        out
    }

    /// Invoke `f(member, score)` for each member whose canonical score lies in
    /// the INCLUSIVE range `[lo, hi]`, ascending (mirrors
    /// SortedSet::for_each_in_score_range, which ranges
    /// `min_for_score(lo)..=max_for_score(hi)`).
    pub fn for_each_in_score_range(&self, lo: f64, hi: f64, f: impl FnMut(&[u8], f64)) {
        self.for_each_in_score_range_impl::<true>(lo, hi, f);
    }

    /// Shared candidate/reference body for same-binary proof. Packed records are sorted by
    /// canonical `(score, member)`, so production stops at the first score above `hi`; the
    /// `EARLY_BREAK=false` arm retains the exact pre-change full scan.
    #[cfg_attr(feature = "bench-reference", inline(never))]
    pub fn for_each_in_score_range_impl<const EARLY_BREAK: bool>(
        &self,
        lo: f64,
        hi: f64,
        mut f: impl FnMut(&[u8], f64),
    ) {
        let (lo, hi) = (canon_zero(lo), canon_zero(hi));
        if !EARLY_BREAK {
            for (member, score) in self.iter() {
                let c = canon_zero(score);
                if c.total_cmp(&lo) != std::cmp::Ordering::Less
                    && c.total_cmp(&hi) != std::cmp::Ordering::Greater
                {
                    f(member, score);
                }
            }
            return;
        }
        for (member, score) in self.iter() {
            let c = canon_zero(score);
            if c.total_cmp(&hi) == std::cmp::Ordering::Greater {
                break;
            }
            if c.total_cmp(&lo) != std::cmp::Ordering::Less {
                f(member, score);
            }
        }
    }

    /// Remove and return the lowest-ranked `(member, score)` (ZPOPMIN).
    pub fn pop_min(&mut self) -> Option<(Vec<u8>, f64)> {
        self.pop_min_with(|item| item.map(|(m, s)| (m.to_vec(), s)))
    }

    pub fn pop_min_with<R>(&mut self, f: impl FnOnce(Option<(&[u8], f64)>) -> R) -> R {
        if self.buf.is_empty() {
            return f(None);
        }
        let (m, score, end) = self.record_at(0);
        let out = f(Some((m, score)));
        self.buf.drain(0..end);
        self.len -= 1;
        if self.len == 0 {
            self.max_member_len = 0;
        }
        out
    }

    /// Remove and return the highest-ranked `(member, score)` (ZPOPMAX).
    pub fn pop_max(&mut self) -> Option<(Vec<u8>, f64)> {
        self.pop_max_impl::<true>()
    }

    pub fn pop_max_with<R>(&mut self, f: impl FnOnce(Option<(&[u8], f64)>) -> R) -> R {
        if self.buf.is_empty() {
            return f(None);
        }
        let mut pos = 0;
        let mut last_start = 0;
        while pos < self.buf.len() {
            last_start = pos;
            let (mlen, m_start) = read_varint(&self.buf, pos);
            let m_end = m_start + mlen;
            pos = m_end + packed_score_len_at(&self.buf, m_end);
        }
        let (m, score, _end) = self.record_at(last_start);
        let out = f(Some((m, score)));
        self.buf.truncate(last_start);
        self.len -= 1;
        if self.len == 0 {
            self.max_member_len = 0;
        }
        out
    }

    /// Shared candidate/reference body for same-binary proof. Finding the final record needs only
    /// record boundaries; production skips every discarded member/score decode, while
    /// `MEMBER_ONLY=false` retains the exact pre-change traversal.
    #[cfg_attr(feature = "bench-reference", inline(never))]
    pub fn pop_max_impl<const MEMBER_ONLY: bool>(&mut self) -> Option<(Vec<u8>, f64)> {
        if self.buf.is_empty() {
            return None;
        }
        // Walk to the last record's start.
        let mut pos = 0;
        let mut last_start = 0;
        if MEMBER_ONLY {
            while pos < self.buf.len() {
                last_start = pos;
                let (mlen, m_start) = read_varint(&self.buf, pos);
                let m_end = m_start + mlen;
                pos = m_end + packed_score_len_at(&self.buf, m_end);
            }
        } else {
            while pos < self.buf.len() {
                last_start = pos;
                let (_member, _score, end) = self.record_at(pos);
                pos = end;
            }
        }
        let (m, score, _end) = self.record_at(last_start);
        let out = (m.to_vec(), score);
        self.buf.truncate(last_start);
        self.len -= 1;
        if self.len == 0 {
            self.max_member_len = 0;
        }
        Some(out)
    }
}

/// Borrowing iterator over `(member, score)` in ascending order.
pub struct PackedZSetIter<'a> {
    pub(crate) buf: &'a [u8],
    pub(crate) pos: usize,
    pub(crate) remaining: usize,
    pub(crate) fixed_elem_len: u8,
}

impl<'a> Iterator for PackedZSetIter<'a> {
    type Item = (&'a [u8], f64);
    fn next(&mut self) -> Option<Self::Item> {
        if self.remaining == 0 {
            return None;
        }
        let (m, s, end) = packed_zset_record_at(self.buf, self.pos, self.fixed_elem_len);
        self.pos = end;
        self.remaining -= 1;
        Some((m, s))
    }

    #[inline]
    fn size_hint(&self) -> (usize, Option<usize>) {
        (self.remaining, Some(self.remaining))
    }
}

impl<'a> ExactSizeIterator for PackedZSetIter<'a> {}

#[inline(always)]
pub(crate) fn packed_zset_record_at(
    buf: &[u8],
    pos: usize,
    fixed_elem_len: u8,
) -> (&[u8], f64, usize) {
    let (m_start, m_end) = if fixed_elem_len != PACKED_VARINT_MODE {
        (pos, pos + usize::from(fixed_elem_len))
    } else {
        let (mlen, ms) = read_varint(buf, pos);
        (ms, ms + mlen)
    };
    let (score, slen) = decode_packed_score_at(buf, m_end);
    (&buf[m_start..m_end], score, m_end + slen)
}

#[inline(always)]
pub(crate) fn packed_zset_skip_record(buf: &[u8], pos: usize, fixed_elem_len: u8) -> usize {
    let m_end = if fixed_elem_len != PACKED_VARINT_MODE {
        pos + usize::from(fixed_elem_len)
    } else {
        let (mlen, ms) = read_varint(buf, pos);
        ms + mlen
    };
    m_end + packed_score_len_at(buf, m_end)
}

pub(crate) fn packed_zset_locate(
    buf: &[u8],
    count: usize,
    fixed_elem_len: u8,
    member: &[u8],
) -> Option<(usize, usize, f64)> {
    if fixed_elem_len != PACKED_VARINT_MODE {
        let flen = usize::from(fixed_elem_len);
        if member.len() != flen {
            return None;
        }
        let mut pos = 0;
        for _ in 0..count {
            let m_end = pos + flen;
            let slen = packed_score_len_at(buf, m_end);
            let end = m_end + slen;
            if buf[pos..m_end] == *member {
                let (score, _) = decode_packed_score_at(buf, m_end);
                return Some((pos, end, score));
            }
            pos = end;
        }
        return None;
    }
    let mut pos = 0;
    while pos < buf.len() {
        let (mlen, m_start) = read_varint(buf, pos);
        let m_end = m_start + mlen;
        let slen = packed_score_len_at(buf, m_end);
        let end = m_end + slen;
        if buf[m_start..m_end] == *member {
            let (score, _) = decode_packed_score_at(buf, m_end);
            return Some((pos, end, score));
        }
        pos = end;
    }
    None
}

pub(crate) fn packed_zset_insert_offset(
    buf: &[u8],
    count: usize,
    fixed_elem_len: u8,
    member: &[u8],
    score: f64,
) -> usize {
    let mut pos = 0;
    for _ in 0..count {
        let (m, s, end) = packed_zset_record_at(buf, pos, fixed_elem_len);
        if zset_cmp(score, member, s, m) == std::cmp::Ordering::Less {
            return pos;
        }
        pos = end;
    }
    buf.len()
}

pub(crate) fn packed_zset_to_varint_bytes(buf: &[u8], count: usize, fixed_elem_len: u8) -> Vec<u8> {
    if fixed_elem_len == PACKED_VARINT_MODE {
        return buf.to_vec();
    }
    let flen = usize::from(fixed_elem_len);
    let mut out = Vec::with_capacity(buf.len() + count);
    let mut pos = 0;
    for _ in 0..count {
        let m_end = pos + flen;
        let slen = packed_score_len_at(buf, m_end);
        write_varint(&mut out, flen);
        out.extend_from_slice(&buf[pos..m_end + slen]);
        pos = m_end + slen;
    }
    out
}

/// Plan single-slab layout for a sorted slice of unique small `(member, score)` pairs.
/// Returns `(needed_bytes, header, total_member_bytes, all_fixed)`.
pub(crate) fn plan_packed_zset_pairs(pairs: &[(&[u8], f64)]) -> (usize, PackedHeader, usize, bool) {
    let first_len = pairs[0].0.len();
    let mut all_fixed = first_len <= PACKED_MAX_VALUE;
    let mut max_member_len = 0_usize;
    let mut total_member_bytes = 0_usize;
    let mut fixed_bytes = 0_usize;
    let mut varint_bytes = 0_usize;
    for &(m, score) in pairs {
        let mlen = m.len();
        if mlen != first_len {
            all_fixed = false;
        }
        max_member_len = max_member_len.max(mlen);
        total_member_bytes += mlen;
        let slen = packed_score_encoded_len(score);
        fixed_bytes += mlen + slen;
        varint_bytes += varint_len(mlen) + mlen + slen;
    }
    let count = u16::try_from(pairs.len()).unwrap_or(u16::MAX);
    if all_fixed && fixed_bytes <= MAX_PACKED_SLAB_DATA {
        (
            fixed_bytes,
            PackedHeader {
                byte_len: fixed_bytes as u16,
                count,
                arg0: first_len as u8,
                arg1: max_member_len.min(usize::from(u8::MAX)) as u8,
                aux: u16::try_from(total_member_bytes).unwrap_or(u16::MAX),
            },
            total_member_bytes,
            true,
        )
    } else {
        (
            varint_bytes,
            PackedHeader {
                byte_len: u16::try_from(varint_bytes).unwrap_or(u16::MAX),
                count,
                arg0: PACKED_VARINT_MODE,
                arg1: max_member_len.min(usize::from(u8::MAX)) as u8,
                aux: u16::try_from(total_member_bytes).unwrap_or(u16::MAX),
            },
            total_member_bytes,
            false,
        )
    }
}

pub(crate) fn fill_packed_zset_pairs(dst: &mut [u8], pairs: &[(&[u8], f64)], all_fixed: bool) {
    let mut pos = 0;
    if all_fixed {
        for &(m, score) in pairs {
            dst[pos..pos + m.len()].copy_from_slice(m);
            pos += m.len();
            let (sbuf, slen) = encode_packed_score_array(score);
            dst[pos..pos + slen].copy_from_slice(&sbuf[..slen]);
            pos += slen;
        }
    } else {
        for &(m, score) in pairs {
            pos = write_varint_into(dst, pos, m.len());
            dst[pos..pos + m.len()].copy_from_slice(m);
            pos += m.len();
            let (sbuf, slen) = encode_packed_score_array(score);
            dst[pos..pos + slen].copy_from_slice(&sbuf[..slen]);
            pos += slen;
        }
    }
}

/// Zero-copy read-only view over a packed sorted set (either a single-allocation
/// `PackedSlab<N>` or a fallback `PackedZSet`).
#[derive(Clone, Copy)]
pub(crate) struct PackedZSetRef<'a> {
    pub(crate) buf: &'a [u8],
    pub(crate) len: usize,
    pub(crate) fixed_elem_len: u8,
    pub(crate) max_member_len: usize,
    pub(crate) total_member_bytes: usize,
}

impl<'a> PackedZSetRef<'a> {
    #[must_use]
    #[inline]
    pub(crate) fn from_packed(p: &'a PackedZSet) -> Self {
        Self {
            buf: &p.buf,
            len: p.len,
            fixed_elem_len: PACKED_VARINT_MODE,
            max_member_len: p.max_member_len,
            total_member_bytes: p.buf.len().saturating_sub(p.len.saturating_mul(2)),
        }
    }

    #[must_use]
    #[inline]
    pub(crate) fn len(&self) -> usize {
        self.len
    }

    #[must_use]
    #[inline]
    pub(crate) fn has_member_longer_than(&self, limit: usize) -> bool {
        if self.max_member_len <= limit {
            return false;
        }
        if self.fixed_elem_len != PACKED_VARINT_MODE {
            return self.len > 0 && usize::from(self.fixed_elem_len) > limit;
        }
        let mut pos = 0;
        while pos < self.buf.len() {
            let (mlen, m_start) = read_varint(self.buf, pos);
            if mlen > limit {
                return true;
            }
            let m_end = m_start + mlen;
            pos = m_end + packed_score_len_at(self.buf, m_end);
        }
        false
    }

    #[must_use]
    #[inline]
    pub(crate) fn get_score(&self, member: &[u8]) -> Option<f64> {
        packed_zset_locate(self.buf, self.len, self.fixed_elem_len, member).map(|(_, _, s)| s)
    }

    #[must_use]
    #[inline]
    pub(crate) fn contains(&self, member: &[u8]) -> bool {
        packed_zset_locate(self.buf, self.len, self.fixed_elem_len, member).is_some()
    }

    #[must_use]
    pub(crate) fn rank(&self, member: &[u8]) -> Option<usize> {
        self.rank_impl::<true>(member)
    }

    #[must_use]
    pub(crate) fn rank_impl<const MEMBER_ONLY: bool>(&self, member: &[u8]) -> Option<usize> {
        if self.fixed_elem_len != PACKED_VARINT_MODE {
            let flen = usize::from(self.fixed_elem_len);
            if member.len() != flen {
                return None;
            }
            let mut pos = 0;
            for idx in 0..self.len {
                let m_end = pos + flen;
                if self.buf[pos..m_end] == *member {
                    return Some(idx);
                }
                pos = m_end + packed_score_len_at(self.buf, m_end);
            }
            return None;
        }
        let mut pos = 0;
        let mut idx = 0;
        while pos < self.buf.len() {
            let (mlen, m_start) = read_varint(self.buf, pos);
            let m_end = m_start + mlen;
            if self.buf[m_start..m_end] == *member {
                return Some(idx);
            }
            idx += 1;
            pos = m_end + packed_score_len_at(self.buf, m_end);
        }
        None
    }

    #[must_use]
    pub(crate) fn rank_with_score(&self, member: &[u8]) -> Option<(usize, f64)> {
        if self.fixed_elem_len != PACKED_VARINT_MODE {
            let flen = usize::from(self.fixed_elem_len);
            if member.len() != flen {
                return None;
            }
            let mut pos = 0;
            for idx in 0..self.len {
                let m_end = pos + flen;
                if self.buf[pos..m_end] == *member {
                    let (score, _) = decode_packed_score_at(self.buf, m_end);
                    return Some((idx, score));
                }
                pos = m_end + packed_score_len_at(self.buf, m_end);
            }
            return None;
        }
        let mut pos = 0;
        let mut idx = 0;
        while pos < self.buf.len() {
            let (mlen, m_start) = read_varint(self.buf, pos);
            let m_end = m_start + mlen;
            if self.buf[m_start..m_end] == *member {
                let (score, _) = decode_packed_score_at(self.buf, m_end);
                return Some((idx, score));
            }
            idx += 1;
            pos = m_end + packed_score_len_at(self.buf, m_end);
        }
        None
    }

    #[must_use]
    #[inline]
    pub(crate) fn iter(&self) -> PackedZSetIter<'a> {
        PackedZSetIter {
            buf: self.buf,
            pos: 0,
            remaining: self.len,
            fixed_elem_len: self.fixed_elem_len,
        }
    }

    pub(crate) fn iter_desc(&self) -> std::iter::Rev<std::vec::IntoIter<(&'a [u8], f64)>> {
        self.iter().collect::<Vec<_>>().into_iter().rev()
    }

    pub(crate) fn for_each_index_slice_asc(
        &self,
        start_idx: usize,
        count: usize,
        mut f: impl FnMut(&'a [u8], f64),
    ) {
        if count == 0 || start_idx >= self.len {
            return;
        }
        let take = count.min(self.len - start_idx);
        let mut pos = 0;
        for _ in 0..start_idx {
            pos = packed_zset_skip_record(self.buf, pos, self.fixed_elem_len);
        }
        for _ in 0..take {
            let (member, score, end) = packed_zset_record_at(self.buf, pos, self.fixed_elem_len);
            f(member, score);
            pos = end;
        }
    }

    pub(crate) fn for_each_index_slice_desc(
        &self,
        start_idx: usize,
        count: usize,
        mut f: impl FnMut(&'a [u8], f64),
    ) {
        if count == 0 || start_idx >= self.len {
            return;
        }
        let take = count.min(self.len - start_idx);
        let asc_start = self.len - start_idx - take;
        let mut pos = 0;
        for _ in 0..asc_start {
            pos = packed_zset_skip_record(self.buf, pos, self.fixed_elem_len);
        }
        let mut window = Vec::with_capacity(take);
        for _ in 0..take {
            let (member, score, end) = packed_zset_record_at(self.buf, pos, self.fixed_elem_len);
            window.push((member, score));
            pos = end;
        }
        for (member, score) in window.into_iter().rev() {
            f(member, score);
        }
    }

    #[must_use]
    pub(crate) fn index_slice_asc(&self, start_idx: usize, count: usize) -> Vec<(Vec<u8>, f64)> {
        let mut out = Vec::new();
        self.for_each_index_slice_asc(start_idx, count, |m, s| out.push((m.to_vec(), s)));
        out
    }

    #[must_use]
    pub(crate) fn index_slice_desc(&self, start_idx: usize, count: usize) -> Vec<(Vec<u8>, f64)> {
        let mut out = Vec::new();
        self.for_each_index_slice_desc(start_idx, count, |m, s| out.push((m.to_vec(), s)));
        out
    }

    pub(crate) fn try_for_each_in_score_range(
        &self,
        lo: f64,
        hi: f64,
        mut f: impl FnMut(&'a [u8], f64) -> std::ops::ControlFlow<()>,
    ) -> std::ops::ControlFlow<()> {
        let (lo, hi) = (canon_zero(lo), canon_zero(hi));
        for (member, score) in self.iter() {
            let c = canon_zero(score);
            if c.total_cmp(&hi) == std::cmp::Ordering::Greater {
                break;
            }
            if c.total_cmp(&lo) != std::cmp::Ordering::Less {
                f(member, score)?;
            }
        }
        std::ops::ControlFlow::Continue(())
    }
}

/// (frankenredis-ym6ih) Pre-optimization delete path, kept ONLY for the A/B
/// micro-bench `swap_remove_perf_legacy_vs_new_ym6ih`. This is the original
/// `swap_remove`: it re-probes the index by field bytes twice (tombstone +
/// repoint) and allocates the moved field's bytes — exactly the per-delete work
/// the slot back-pointer + `lookup_slot` change eliminates.
#[cfg(test)]
impl CompactFieldMap {
    fn tombstone_slot_legacy(&mut self, field: &[u8]) {
        let mask = self.slots.len() - 1;
        let mut slot = (self.hash(field) as usize) & mask;
        loop {
            let s = self.slots[slot];
            if s >= 2 {
                let pos = (s - 2) as usize;
                let (fr, _) = cfm_decode(&self.buf, self.order[pos]);
                if &self.buf[fr] == field {
                    self.slots[slot] = CFM_TOMB;
                    self.tombs += 1;
                    return;
                }
            }
            slot = (slot + 1) & mask;
        }
    }

    fn repoint_slot_legacy(&mut self, field: &[u8], pos: usize) {
        let mask = self.slots.len() - 1;
        let mut slot = (self.hash(field) as usize) & mask;
        loop {
            let s = self.slots[slot];
            if s >= 2 {
                let cur = (s - 2) as usize;
                let (fr, _) = cfm_decode(&self.buf, self.order[cur]);
                if &self.buf[fr] == field {
                    self.slots[slot] = (pos as u32) + 2;
                    return;
                }
            }
            slot = (slot + 1) & mask;
        }
    }

    fn swap_remove_legacy(&mut self, field: &[u8]) -> Option<Vec<u8>> {
        let pos = self.lookup(field)?;
        let off = self.order[pos];
        let (_, vr) = cfm_decode(&self.buf, off);
        let value = self.buf[vr].to_vec();
        self.dead += self.entry_size(off);
        self.tombstone_slot_legacy(field);
        let last = self.order.len() - 1;
        if pos != last {
            let moved_off = self.order[last];
            self.order[pos] = moved_off;
            let (mfr, _) = cfm_decode(&self.buf, moved_off);
            let mfield = self.buf[mfr].to_vec();
            self.repoint_slot_legacy(&mfield, pos);
        }
        self.order.pop();
        // Keep `slot_of` length consistent with `order` so `rehash`/`maybe_compact`
        // stay sound for repeated legacy deletes (legacy never reads `slot_of`).
        self.slot_of.pop();
        self.maybe_compact();
        Some(value)
    }
}

#[cfg(test)]
mod tests {

    /// (frankenredis-qj6jn) `pop_front` now keeps the chunk in REVERSED physical order so the
    /// removal is a `Vec::pop` instead of a `Vec::remove(0)`. `front_biased` changes the meaning of
    /// every index into a chunk, so this drives the operations that index one — against a plain
    /// `Vec` model, over lists built at the BACK, at the FRONT and at BOTH ends, at lengths that
    /// straddle the 128-entry chunk boundary.
    ///
    /// The interleaved phase is the point: a chunk left front-biased by a pop is then pushed into,
    /// read through `get`, and iterated, which is exactly where a forgotten reversal would show as
    /// a wrong ORDER rather than a wrong length.
    #[test]
    fn pop_front_preserves_order_against_a_vec_model_qj6jn() {
        for len in [1usize, 2, 127, 128, 129, 300] {
            for build in ["back", "front", "both"] {
                let mut list = super::ListValue::default();
                let mut model: std::collections::VecDeque<Vec<u8>> =
                    std::collections::VecDeque::new();
                for i in 0..len {
                    let e = format!("{build}{i:05}").into_bytes();
                    match build {
                        "back" => {
                            list.push_back(e.clone());
                            model.push_back(e);
                        }
                        "front" => {
                            list.push_front(e.clone());
                            model.push_front(e);
                        }
                        _ => {
                            if i % 2 == 0 {
                                list.push_back(e.clone());
                                model.push_back(e);
                            } else {
                                list.push_front(e.clone());
                                model.push_front(e);
                            }
                        }
                    }
                }

                // Phase 1: pop a third from the front, checking each value AND the surviving order.
                for _ in 0..(len / 3) {
                    assert_eq!(
                        list.pop_front(),
                        model.pop_front(),
                        "{build}/{len}: popped value diverged"
                    );
                    let got: Vec<Vec<u8>> = list.iter().map(<[u8]>::to_vec).collect();
                    let want: Vec<Vec<u8>> = model.iter().cloned().collect();
                    assert_eq!(got, want, "{build}/{len}: order diverged after a pop");
                }

                // Phase 2: push into the now-biased chunk from BOTH ends, then index and iterate.
                for i in 0..4usize {
                    let b = format!("B{i}").into_bytes();
                    let f = format!("F{i}").into_bytes();
                    list.push_back(b.clone());
                    model.push_back(b);
                    list.push_front(f.clone());
                    model.push_front(f);
                }
                let got: Vec<Vec<u8>> = list.iter().map(<[u8]>::to_vec).collect();
                let want: Vec<Vec<u8>> = model.iter().cloned().collect();
                assert_eq!(
                    got, want,
                    "{build}/{len}: order diverged after interleaved pushes"
                );
                for idx in [0usize, 1, want.len() / 2, want.len() - 1] {
                    assert_eq!(
                        list.get(idx).map(<[u8]>::to_vec),
                        want.get(idx).cloned(),
                        "{build}/{len}: get({idx}) diverged"
                    );
                }

                // Phase 3: drain the rest from the front and from the back, alternating.
                while !model.is_empty() {
                    assert_eq!(
                        list.pop_front(),
                        model.pop_front(),
                        "{build}/{len}: drain front"
                    );
                    assert_eq!(
                        list.pop_back(),
                        model.pop_back(),
                        "{build}/{len}: drain back"
                    );
                }
                assert_eq!(
                    list.len(),
                    0,
                    "{build}/{len}: list not empty after draining"
                );
                assert_eq!(
                    list.pop_front(),
                    None,
                    "{build}/{len}: pop on empty must be None"
                );
            }
        }
    }

    /// (frankenredis-qj6jn) `for_each_borrowed` hoists the chunk-kind match out of the per-element
    /// loop. It must yield EXACTLY what `iter()` yields, in the same order, for every
    /// representation the list can be in — Packed, a Deque of retained listpack chunks, a Deque of
    /// owned chunks, and the `front_biased` owned chunk whose physical order is REVERSED.
    ///
    /// The reversal is the reason this test builds its lists by pushing at both ends rather than
    /// only at the back: an implementation that forgot `front_biased` would pass a back-built
    /// corpus and return a list's head-inserted region backwards.
    #[test]
    fn for_each_borrowed_matches_iter_for_every_repr_qj6jn() {
        let mut shapes: Vec<(&str, super::ListValue)> = Vec::new();

        let mut empty = super::ListValue::default();
        shapes.push(("empty", std::mem::take(&mut empty)));

        for len in [1usize, 7, 127, 128, 129, 300, 600] {
            let mut back = super::ListValue::default();
            for i in 0..len {
                back.push_back(format!("b{i:04}").into_bytes());
            }
            shapes.push(("back", back));

            let mut front = super::ListValue::default();
            for i in 0..len {
                front.push_front(format!("f{i:04}").into_bytes());
            }
            shapes.push(("front", front));

            let mut both = super::ListValue::default();
            for i in 0..len {
                if i % 2 == 0 {
                    both.push_back(format!("x{i:04}").into_bytes());
                } else {
                    both.push_front(format!("y{i:04}").into_bytes());
                }
            }
            shapes.push(("both", both));
        }

        for (name, list) in &shapes {
            let want: Vec<Vec<u8>> = list.iter().map(<[u8]>::to_vec).collect();
            let mut got: Vec<Vec<u8>> = Vec::new();
            list.for_each_borrowed(|m| got.push(m.to_vec()));
            assert_eq!(got, want, "{name} list of {} diverged", list.len());
            assert_eq!(got.len(), list.len(), "{name}: wrong count");
        }
    }

    /// (frankenredis-qj6jn) `list_lp_int` folds its own decimal now instead of going through
    /// `i64`'s `FromStr`. The reference here IS the standard library parse, which is the thing
    /// the fold replaced — an independent implementation by construction, so this is not
    /// tautological. It must agree on the accepted set AND on the value, including the
    /// asymmetric `i64::MIN` magnitude and every overflow just past the boundary.
    #[test]
    fn list_lp_int_open_coded_fold_matches_the_std_parse_qj6jn() {
        fn reference(entry: &[u8]) -> Option<i64> {
            if entry.is_empty() || entry.len() >= 21 {
                return None;
            }
            if !super::list_lp_int_bytes_are_canonical(entry) {
                return None;
            }
            std::str::from_utf8(entry).ok()?.parse().ok()
        }

        let mut corpus: Vec<Vec<u8>> = Vec::new();
        for edge in [
            0i128,
            127,
            4095,
            32767,
            8_388_607,
            2_147_483_647,
            i64::MAX as i128,
            i64::MIN as i128,
            10_000_000_000_000_000_000,
        ] {
            for delta in [-2i128, -1, 0, 1, 2] {
                corpus.push(format!("{}", edge + delta).into_bytes());
                corpus.push(format!("{}", -(edge + delta)).into_bytes());
            }
        }
        // Non-canonical and non-numeric forms, plus the 20/21-byte length boundary.
        // Space-separated so the table reads as a table; the entries containing a space are
        // added on their own line below.
        for s in "- +1 007 -0 00 1.5 12a 1e3 --1 0 99999999999999999999 999999999999999999999 \
                  -99999999999999999999 9223372036854775808 -9223372036854775809 \
                  18446744073709551615 18446744073709551616"
            .split(' ')
        {
            corpus.push(s.as_bytes().to_vec());
        }
        for s in ["", " 1", "1 "] {
            corpus.push(s.as_bytes().to_vec());
        }
        for n in -1050i64..1050 {
            corpus.push(format!("{n}").into_bytes());
        }
        for elem in &corpus {
            assert_eq!(
                super::list_lp_int(elem),
                reference(elem),
                "open-coded fold diverged from the std parse for {:?}",
                String::from_utf8_lossy(elem)
            );
        }
    }

    /// (frankenredis-qj6jn) The first-byte split in `list_lp_entry_bytes` must be EXACT, not a
    /// heuristic: an element whose first byte is neither a digit nor `-` cannot be canonical
    /// decimal, so it takes the string branch without consulting `list_lp_int`.
    ///
    /// The reference below is the FUSED form the split replaced, written out here rather than
    /// called, so this is two independent expressions of the same rule and not a tautology
    /// (`feedback_test_oracle_derived_from_source_is_tautological`). Delete it when
    /// `list_lp_entry_bytes` is deleted.
    #[test]
    fn list_lp_entry_bytes_split_matches_the_fused_reference_qj6jn() {
        fn fused_reference(elem: &[u8]) -> u64 {
            let data_len: u64 = if let Some(v) = super::list_lp_int(elem) {
                if (0..=127).contains(&v) {
                    1
                } else if (-4096..=4095).contains(&v) {
                    2
                } else if i16::try_from(v).is_ok() {
                    3
                } else if (-8_388_608..=8_388_607).contains(&v) {
                    4
                } else if i32::try_from(v).is_ok() {
                    5
                } else {
                    9
                }
            } else {
                let header = if elem.len() < 64 {
                    1
                } else if elem.len() < 4096 {
                    2
                } else {
                    5
                };
                header + elem.len() as u64
            };
            data_len + super::list_lp_backlen_bytes(data_len)
        }

        let mut corpus: Vec<Vec<u8>> = Vec::new();
        // Space-separated so the table reads as a table. Three groups, in order: canonical and
        // near-canonical decimals at every width boundary; digit- or `-`-leading strings that are
        // NOT canonical integers, which the first-byte test deliberately does not decide; and
        // elements whose first byte DOES decide them.
        for s in "0 -0 007 00 1 127 128 -1 4095 4096 -4095 -4096 -4097 32767 32768 -32768 \
                  -32769 8388607 8388608 -8388608 -8388609 2147483647 2147483648 -2147483648 \
                  -2147483649 9223372036854775807 -9223372036854775808 9223372036854775808 \
                  -9223372036854775809 99999999999999999999999 \
                  12a 0x10 1.5 - --1 -a +5 1e3 0.0 \
                  v vvvvvvvvvv00001 a1 +1 /1 :1 abc"
            .split(' ')
        {
            corpus.push(s.as_bytes().to_vec());
        }
        // The empty element, the two entries that contain a space, and a high byte.
        for s in ["", "1 ", " 1", "\u{7f}9"] {
            corpus.push(s.as_bytes().to_vec());
        }
        // Byte values around the ASCII digit block, so an off-by-one in the first-byte test
        // shows up rather than hiding between '0' and '9'.
        for b in [
            b'\0', b'/', b'0', b'5', b'9', b':', b',', b'-', b'.', 0x80, 0xff,
        ] {
            corpus.push(vec![b]);
            corpus.push(vec![b, b'2', b'3']);
        }
        // String-header and backlen boundaries.
        for len in [1usize, 62, 63, 64, 65, 4094, 4095, 4096, 4097] {
            corpus.push(vec![b'v'; len]);
            corpus.push(vec![b'7'; len]);
            let mut neg = vec![b'-'];
            neg.extend(std::iter::repeat_n(b'7', len));
            corpus.push(neg);
        }

        for elem in &corpus {
            assert_eq!(
                super::list_lp_entry_bytes(elem),
                fused_reference(elem),
                "split diverged from the fused reference for {:?}",
                String::from_utf8_lossy(&elem[..elem.len().min(24)])
            );
        }
    }
    /// (frankenredis-fosf1) Can the PACKED hash representation carry a DUPLICATE field,
    /// the way redis 7.2.4 carries one in a listpack?
    ///
    /// This is the load-bearing unknown for removing RESTORE's dup check. Redis with the
    /// default `sanitize-dump-payload no` does no duplicate detection at all: it attaches
    /// the listpack verbatim, so `{f1:v1, f1:v2}` restores and then reports HLEN 2,
    /// HGETALL [f1,v1,f1,v2] and HGET f1 -> v1 (FIRST wins). fr rejects the payload
    /// outright today. Before deleting the check in `hash_from_listpack_spans` we have to
    /// know whether the structure underneath can even represent what redis keeps --
    /// deleting a guard whose invariant the storage still relies on would turn a rejected
    /// payload into a corrupt hash, which is strictly worse than the parity gap.
    ///
    /// The test deliberately violates `from_unique_pairs_borrowed`'s documented "no
    /// duplicates" contract, because that contract is exactly what is in question.
    #[test]
    fn packed_hash_representation_carries_a_duplicate_field_like_redis_does() {
        let pairs: Vec<(&[u8], &[u8])> = vec![(b"f1", b"v1"), (b"f1", b"v2")];
        let m = super::HashFieldMap::from_unique_pairs_borrowed(&pairs);
        assert!(
            m.is_packed(),
            "a 2-field hash must take the packed path; this test says nothing about the \
             hashtable tier, whose append_known_absent genuinely requires uniqueness"
        );
        // redis: HLEN -> 2. Both entries are kept, not collapsed.
        assert_eq!(
            m.len(),
            2,
            "redis keeps BOTH entries; a collapse to 1 means the \
                                packed map cannot represent what RESTORE must store"
        );
        // redis: HGET f1 -> v1, the FIRST occurrence.
        assert_eq!(
            m.get(b"f1"),
            Some(&b"v1"[..]),
            "lookup must resolve to the FIRST \
                                                    occurrence, as redis does"
        );
        // redis: HGETALL -> [f1,v1,f1,v2], insertion order, duplicate included.
        assert_eq!(m.get_index(0), Some((&b"f1"[..], &b"v1"[..])));
        assert_eq!(m.get_index(1), Some((&b"f1"[..], &b"v2"[..])));
    }

    #[test]
    fn verbatim_rdb_hash_listpack_indexes_reads_and_materializes_on_write_qj6jn() {
        let blob = fr_persist::encode_listpack_strings_blob(&[
            b"alpha".as_slice(),
            b"one".as_slice(),
            b"beta".as_slice(),
            b"2".as_slice(),
        ])
        .expect("fixture listpack encodes");
        let mut map = super::HashFieldMap::try_from_rdb_listpack(blob, 512, 64)
            .expect("valid listpack")
            .expect("unique small listpack retains its raw payload");
        assert!(map.is_listpack());
        assert_eq!(map.get(b"alpha"), Some(&b"one"[..]));
        assert_eq!(map.get(b"beta"), Some(&b"2"[..]));
        assert_eq!(
            map.get(b"absent"),
            None,
            "a hash collision must not invent a field"
        );
        assert_eq!(
            map.iter().collect::<Vec<_>>(),
            vec![(&b"alpha"[..], &b"one"[..]), (&b"beta"[..], &b"2"[..])]
        );

        assert_eq!(
            map.insert(b"alpha".to_vec(), b"replaced".to_vec()),
            Some(b"one".to_vec())
        );
        assert!(map.is_packed());
        assert_eq!(map.get(b"alpha"), Some(&b"replaced"[..]));
        assert_eq!(map.get(b"beta"), Some(&b"2"[..]));

        let duplicate = fr_persist::encode_listpack_strings_blob(&[
            b"field".as_slice(),
            b"first".as_slice(),
            b"field".as_slice(),
            b"last".as_slice(),
        ])
        .expect("duplicate fixture encodes");
        assert!(
            super::HashFieldMap::try_from_rdb_listpack(duplicate, 512, 64)
                .expect("duplicate is structurally valid")
                .is_err(),
            "RDB-load duplicates must retain the established last-wins fallback"
        );
    }

    use super::{
        ChunkedList, CompactFieldMap, CompactStrSet, GenericSet, HashFieldMap, LIST_CHUNK_TARGET,
        ListChunk, ListRepr, ListValue, PACKED_MAX_ENTRIES, PACKED_MAX_VALUE,
        PACKED_STREAM_NODE_MAX_ENTRIES, PackedList, PackedStrMap, PackedStrSet, PackedStreamFields,
        PackedStreamLog, PackedZSet, read_varint_impl, write_varint, zset_cmp,
    };
    use fr_persist::listpack::{RetainedListpackValueSpan, decode_retained_listpack_spans};

    /// (frankenredis-33832) The fused single-pass tier/budget loop in the two RESTORE
    /// bulk builders must choose the SAME tier as the two-walk form it replaced.
    ///
    /// The reference here is the original predicate written out longhand, not a
    /// restatement of the new loop, and the matrix straddles both thresholds in both
    /// directions: exactly at `PACKED_MAX_ENTRIES`, one over it, an oversized member
    /// at the FIRST position (where the old `all` short-circuited immediately) and at
    /// the LAST (where it scanned everything), plus the empty case.
    #[test]
    fn fused_tier_selection_matches_the_two_walk_form_it_replaced() {
        // Every member must be DISTINCT. These builders carry `unique` in their name
        // as a precondition and dedupe, so a repeated member silently changes the
        // count and would mask the tier comparison this test exists to make — which
        // is exactly how the first draft of this test failed.
        let big = vec![b'x'; PACKED_MAX_VALUE + 1];
        let distinct = |i: usize| format!("m{i:05}").into_bytes();

        let mut shapes: Vec<(&str, Vec<Vec<u8>>)> = vec![
            ("empty", vec![]),
            ("one small", vec![distinct(0)]),
            (
                "oversized first",
                vec![big.clone(), distinct(1), distinct(2)],
            ),
            (
                "oversized last",
                vec![distinct(1), distinct(2), big.clone()],
            ),
            ("exactly at max value", vec![vec![b'z'; PACKED_MAX_VALUE]]),
        ];
        shapes.push((
            "exactly at max entries",
            (0..PACKED_MAX_ENTRIES).map(distinct).collect(),
        ));
        shapes.push((
            "one over max entries",
            (0..=PACKED_MAX_ENTRIES).map(distinct).collect(),
        ));

        for (label, members) in &shapes {
            // The ORIGINAL two-walk predicate, written out as the oracle.
            let expect_packed = members.len() <= PACKED_MAX_ENTRIES
                && members.iter().all(|m| m.len() <= PACKED_MAX_VALUE);
            let expect_bytes: usize = members.iter().map(|m| m.len() + 2).sum();

            let built = GenericSet::from_unique_str_members(members);
            assert_eq!(
                built.is_packed_storage(),
                expect_packed,
                "{label}: set tier diverged from the two-walk predicate"
            );
            assert_eq!(built.len(), members.len(), "{label}: member count changed");
            let fused_bytes: usize = members.iter().map(|m| m.len() + 2).sum();
            assert_eq!(fused_bytes, expect_bytes, "{label}: byte budget diverged");

            // Same matrix through the hash builder, whose pair predicate is the twin.
            // Fields are the distinct members; one short constant value keeps the
            // VALUE side out of the tier decision except where the field forces it.
            let value = b"v".as_slice();
            let pairs: Vec<(&[u8], &[u8])> =
                members.iter().map(|m| (m.as_slice(), value)).collect();
            let expect_hash = pairs.len() > PACKED_MAX_ENTRIES
                || pairs
                    .iter()
                    .any(|(f, v)| f.len() > PACKED_MAX_VALUE || v.len() > PACKED_MAX_VALUE);
            let map = HashFieldMap::from_unique_pairs_borrowed(&pairs);
            assert_eq!(
                map.is_hash(),
                expect_hash,
                "{label}: hash tier diverged from the two-walk predicate"
            );
            assert_eq!(map.len(), pairs.len(), "{label}: field count changed");
        }
    }

    // (frankenredis-pipsm) The single-byte varint fast path must return exactly what the
    // generic shift-accumulate loop returns — value AND cursor — for every encoding width,
    // at offset 0 and after a prefix, walking multi-varint sequences.
    #[test]
    fn varint_fast_path_matches_generic_loop() {
        let mut values: Vec<usize> = (0..=4096).collect();
        for boundary in [
            0x7f_usize,
            0x80,
            0x3fff,
            0x4000,
            0x001f_ffff,
            0x0020_0000,
            0x0fff_ffff,
            0x1000_0000,
            usize::MAX >> 1,
            usize::MAX,
        ] {
            values.extend_from_slice(&[boundary.saturating_sub(1), boundary]);
        }
        let mut buf = vec![0xAAu8; 3]; // non-varint prefix padding
        let mut positions = Vec::new();
        for &v in &values {
            positions.push(buf.len());
            write_varint(&mut buf, v);
        }
        for (&v, &pos) in values.iter().zip(&positions) {
            let fast = read_varint_impl::<true>(&buf, pos);
            let slow = read_varint_impl::<false>(&buf, pos);
            assert_eq!(
                fast, slow,
                "varint decode differs for value {v} at pos {pos}"
            );
            assert_eq!(fast.0, v, "decoded value wrong for {v}");
        }
        // Sequential walk with the fast path lands exactly where the slow walk lands.
        let (mut pf, mut ps) = (3usize, 3usize);
        for &v in &values {
            let (fv, fnext) = read_varint_impl::<true>(&buf, pf);
            let (sv, snext) = read_varint_impl::<false>(&buf, ps);
            assert_eq!((fv, fnext), (sv, snext));
            assert_eq!(fv, v);
            pf = fnext;
            ps = snext;
        }
        assert_eq!(pf, buf.len());
    }

    #[test]
    fn list_lp_int_canonical_probe_matches_roundtrip_without_alloc_bssrh() {
        fn old_roundtrip_int(entry: &[u8]) -> Option<i64> {
            if entry.is_empty() || entry.len() >= 21 {
                return None;
            }
            let value: i64 = std::str::from_utf8(entry).ok()?.parse().ok()?;
            if value.to_string().as_bytes() == entry {
                Some(value)
            } else {
                None
            }
        }

        fn old_entry_bytes(elem: &[u8]) -> u64 {
            let data_len: u64 = if let Some(v) = old_roundtrip_int(elem) {
                if (0..=127).contains(&v) {
                    1
                } else if (-4096..=4095).contains(&v) {
                    2
                } else if i16::try_from(v).is_ok() {
                    3
                } else if (-8_388_608..=8_388_607).contains(&v) {
                    4
                } else if i32::try_from(v).is_ok() {
                    5
                } else {
                    9
                }
            } else {
                let header = if elem.len() < 64 {
                    1
                } else if elem.len() < 4096 {
                    2
                } else {
                    5
                };
                header + elem.len() as u64
            };
            data_len + super::list_lp_backlen_bytes(data_len)
        }

        let cases: &[&[u8]] = &[
            b"",
            b"0",
            b"-0",
            b"00",
            b"007",
            b"+1",
            b"1",
            b"-1",
            b"127",
            b"128",
            b"-4096",
            b"4095",
            b"32767",
            b"32768",
            b"-8388608",
            b"8388607",
            b"2147483647",
            b"2147483648",
            b"-9223372036854775808",
            b"9223372036854775807",
            b"9223372036854775808",
            b"-9223372036854775809",
            b"18446744073709551615",
            b"1a",
            b"-",
            b"123456789012345678901",
        ];

        for case in cases {
            assert_eq!(
                super::list_lp_int(case),
                old_roundtrip_int(case),
                "canonical integer parse mismatch for {:?}",
                std::str::from_utf8(case).unwrap_or("<non-utf8>")
            );
            assert_eq!(
                super::list_lp_entry_bytes(case),
                old_entry_bytes(case),
                "listpack byte sizing changed for {:?}",
                std::str::from_utf8(case).unwrap_or("<non-utf8>")
            );
        }

        assert_eq!(super::list_lp_int(b"0"), Some(0));
        assert_eq!(super::list_lp_int(b"-9223372036854775808"), Some(i64::MIN));
        assert_eq!(super::list_lp_int(b"9223372036854775807"), Some(i64::MAX));
        assert_eq!(super::list_lp_int(b"-0"), None);
        assert_eq!(super::list_lp_int(b"+1"), None);
        assert_eq!(super::list_lp_int(b"9223372036854775808"), None);
    }

    #[test]
    fn packed_stream_fields_round_trips_p8wd1() {
        // PackedStreamFields must losslessly round-trip an ORDERED list of
        // (field, value) pairs (incl. empty, binary, duplicate field names),
        // matching the former Vec<(Vec<u8>,Vec<u8>)> exactly.
        let cases: Vec<Vec<(Vec<u8>, Vec<u8>)>> = vec![
            vec![],
            vec![(b"f".to_vec(), b"v".to_vec())],
            vec![
                (b"field_a".to_vec(), b"value_data_1".to_vec()),
                (b"field_b".to_vec(), b"".to_vec()),
                (b"field_a".to_vec(), b"dup_field_name".to_vec()),
                (b"\x00\xff".to_vec(), b"\r\n\x00bin".to_vec()),
            ],
            (0..200)
                .map(|i| (format!("f{i}").into_bytes(), format!("v{i}").into_bytes()))
                .collect(),
        ];
        for pairs in cases {
            let packed = PackedStreamFields::from_pairs(&pairs);
            assert_eq!(packed.len(), pairs.len());
            assert_eq!(packed.is_empty(), pairs.is_empty());
            assert_eq!(packed.to_pairs(), pairs, "to_pairs round-trip");
            let iter: Vec<(Vec<u8>, Vec<u8>)> = packed
                .iter()
                .map(|(f, v)| (f.to_vec(), v.to_vec()))
                .collect();
            assert_eq!(iter, pairs, "iter order/content");
            // Rebuilding from a borrowed-pair slice matches.
            let refs: Vec<(&[u8], &[u8])> = pairs
                .iter()
                .map(|(f, v)| (f.as_slice(), v.as_slice()))
                .collect();
            assert_eq!(PackedStreamFields::from_pairs(&refs), packed);
        }
    }
    #[test]
    fn packed_stream_dictionary_reserve_path_round_trips_many_distinct_names() {
        // (BlackThrush 2026-08-26) Covers the branch `FieldDict::reserve` fires on.
        // The reserve is gated on the NINTH distinct field name reaching the index
        // (`RESERVE_AFTER = 8`), and nothing here exercised a stream with more
        // distinct names than that -- so the gate, and the arena size it
        // EXTRAPOLATES from the first eight names, were both untested.
        //
        // What this CAN and CANNOT catch, stated plainly: `reserve` is capacity-only,
        // so a badly-extrapolated size cannot fail an assertion here -- it only
        // costs a later reallocation. What it does catch is the gate corrupting the
        // dictionary: a reserve that ran at the wrong moment, or against the wrong
        // vector, would disturb first-seen order or the assigned indices, and every
        // field would then resolve to the wrong span. Names are deliberately UNEVEN
        // in length and grow well past the mean of the first eight so that any
        // off-by-one in the span bookkeeping shows up as mismatched bytes rather
        // than as a coincidentally-equal short name.
        type Pairs = Vec<(Vec<u8>, Vec<u8>)>;
        let mk = |i: u64| -> Pairs {
            vec![
                (
                    format!("f{}{}", i, "x".repeat((i as usize % 37) * 3)).into_bytes(),
                    format!("value_{i}").into_bytes(),
                ),
                (
                    format!("g{}{}", i, "y".repeat(i as usize % 11)).into_bytes(),
                    vec![0u8, 0xff, b'\n'],
                ),
            ]
        };
        let entries: Vec<((u64, u64), Pairs)> = (0..400u64).map(|i| ((i + 1, 1), mk(i))).collect();
        type BorrowedEntry<'a> = ((u64, u64), &'a [(Vec<u8>, Vec<u8>)]);
        let borrowed: Vec<BorrowedEntry<'_>> =
            entries.iter().map(|(id, p)| (*id, p.as_slice())).collect();

        // Both hint shapes: an accurate hint (fires the reserve) and no hint at all
        // (must behave identically -- the reserve is an optimisation, not a
        // precondition).
        for (arena_hint, field_hint) in [(0usize, 0usize), (16_384, 800)] {
            let log = PackedStreamLog::from_sorted_entries_impl::<_, _, _, true>(
                borrowed.iter().map(|(id, p)| (*id, *p)),
                arena_hint,
                field_hint,
            );
            assert_eq!(log.len(), entries.len(), "entry count (hint {field_hint})");
            for (id, pairs) in &entries {
                let got = log.get(*id).expect("entry present");
                assert_eq!(
                    got.to_pairs(),
                    *pairs,
                    "field/value round-trip for {id:?} (hint {field_hint})"
                );
            }
        }
    }

    #[test]
    fn packed_stream_log_matches_btreemap_oracle_p8wd1() {
        use std::collections::BTreeMap;
        // PackedStreamLog must be a drop-in for BTreeMap<StreamId,
        // PackedStreamFields>: same get/range/iter/last/first results and the
        // SAME packed bytes per entry, across insert (monotonic XADD), overwrite,
        // remove (XDEL), and front-trim (XTRIM) — including compaction churn.
        type Pairs = Vec<(Vec<u8>, Vec<u8>)>;
        let mk = |i: u64| -> Pairs {
            vec![
                (b"field_a".to_vec(), format!("value_{i}").into_bytes()),
                (b"field_b".to_vec(), format!("more_{i}").into_bytes()),
                (b"seq".to_vec(), i.to_string().into_bytes()),
            ]
        };
        let mut log = PackedStreamLog::new();
        let mut oracle: BTreeMap<(u64, u64), Pairs> = BTreeMap::new();
        // Monotonic XADD of 1000 entries.
        for i in 0..1000u64 {
            let id = (i, 0);
            let pairs = mk(i);
            assert_eq!(
                log.insert(id, &pairs),
                oracle.insert(id, pairs.clone()).is_some()
            );
        }
        // Overwrite a few ids (XSETID/replace semantics).
        for i in [10u64, 500, 999] {
            let pairs = mk(i + 10_000);
            assert!(log.insert((i, 0), &pairs)); // existed
            oracle.insert((i, 0), pairs);
        }
        // XDEL a scattered third (forces dead bytes + eventual compaction).
        for i in (0..1000u64).step_by(3) {
            assert_eq!(log.remove((i, 0)), oracle.remove(&(i, 0)).is_some());
        }
        // XTRIM-style front trim of the oldest 100 surviving ids.
        let trim: Vec<(u64, u64)> = oracle.keys().take(100).copied().collect();
        for id in trim {
            assert!(log.remove(id));
            oracle.remove(&id);
        }
        // Equivalence: len, get (incl. exact decoded pairs), full iter, ranges.
        assert_eq!(log.len(), oracle.len());
        assert_eq!(log.first_id(), oracle.keys().next().copied());
        assert_eq!(log.last_id(), oracle.keys().next_back().copied());
        assert!(
            log.nodes.len() + usize::from(log.tail.is_some()) < oracle.len(),
            "stream entries are grouped into nodes"
        );
        assert!(
            log.nodes
                .values()
                .chain(log.tail.iter())
                .all(|node| node.entries.len() <= PACKED_STREAM_NODE_MAX_ENTRIES),
            "each stream node obeys Redis's default stream-node-max-entries cap"
        );
        for (id, want) in &oracle {
            let got = log.get(*id).expect("present");
            // SAMEFIELDS encodes field NAMES once in the dict + a per-entry
            // index, so the raw arena bytes differ from the old per-entry-name
            // layout; the DECODED pairs (what DUMP/XRANGE/DIGEST observe) must be
            // identical.
            assert_eq!(&got.to_pairs(), want, "fields for {id:?}");
            assert_eq!(got.len(), want.len());
        }
        assert!(log.get((1, 0)).is_none()); // trimmed
        // Full iteration matches the oracle order/content.
        let log_iter: Vec<((u64, u64), Pairs)> =
            log.iter().map(|(id, f)| (*id, f.to_pairs())).collect();
        let oracle_iter: Vec<((u64, u64), Pairs)> =
            oracle.iter().map(|(id, p)| (*id, p.clone())).collect();
        assert_eq!(log_iter, oracle_iter, "iter equivalence");
        // XRANGE/XREVRANGE boundary shapes, including ranges entirely outside
        // the stream and bounds that start in an inter-entry gap.
        use std::ops::Bound::{Excluded, Included, Unbounded};
        let range_cases = [
            ("unbounded", (Unbounded, Unbounded)),
            ("below-first", (Included((0, 0)), Excluded((1, 0)))),
            ("included", (Included((300, 0)), Included((700, 0)))),
            ("excluded-gap", (Excluded((300, 0)), Excluded((700, 0)))),
            ("gap-start", (Included((350, 1)), Included((700, 0)))),
            ("above-last", (Excluded((2_000, 0)), Unbounded)),
        ];
        for (label, bounds) in range_cases {
            let log_range: Vec<(u64, u64)> = log.range(bounds).map(|(id, _)| *id).collect();
            let oracle_range: Vec<(u64, u64)> = oracle.range(bounds).map(|(id, _)| *id).collect();
            assert_eq!(log_range, oracle_range, "{label} forward range");
            assert_eq!(
                log.range(bounds)
                    .rev()
                    .map(|(id, _)| *id)
                    .collect::<Vec<_>>(),
                oracle_range.into_iter().rev().collect::<Vec<_>>(),
                "{label} reversed range"
            );
        }
        // Arena did not leak unbounded dead bytes after all the churn.
        assert!(
            log.arena.len()
                <= (log.dead
                    + oracle_iter
                        .iter()
                        .map(|(_, p)| { PackedStreamFields::from_pairs(p).buf.len() })
                        .sum::<usize>())
                    + 1
        );
    }

    #[test]
    fn packed_stream_monotonic_append_matches_fallback_he1yu() {
        type Pairs = Vec<(Vec<u8>, Vec<u8>)>;
        let pairs =
            |i: u64| -> Pairs { vec![(b"field".to_vec(), format!("value:{i}").into_bytes())] };
        let assert_same = |candidate: &PackedStreamLog, fallback: &PackedStreamLog| {
            assert_eq!(candidate.arena, fallback.arena);
            // The dictionary is now an arena plus spans; compare BOTH halves, which
            // is the same assertion (identical names in identical order).
            assert_eq!(candidate.dict, fallback.dict);
            assert_eq!(candidate.dead, fallback.dead);
            assert_eq!(candidate.len, fallback.len);
            let contents = |log: &PackedStreamLog| {
                log.iter()
                    .map(|(id, fields)| (*id, fields.to_pairs()))
                    .collect::<Vec<_>>()
            };
            assert_eq!(contents(candidate), contents(fallback));
            assert_eq!(candidate.bench_node_layout(), fallback.bench_node_layout());
        };

        let mut candidate = PackedStreamLog::new();
        let mut fallback = PackedStreamLog::new();
        // Cross 99/100/101 and a second full-node boundary.
        for i in 1..=201_u64 {
            let fields = pairs(i);
            assert_eq!(
                candidate.insert((i, 0), &fields),
                fallback.bench_insert_fallback((i, 0), &fields)
            );
        }
        assert_same(&candidate, &fallback);

        // Equal-ID overwrite plus front and full-middle insertions retain the
        // exact B-tree lookup/split fallback and node boundaries.
        let overwritten = pairs(10_000);
        assert_eq!(
            candidate.insert((100, 0), &overwritten),
            fallback.bench_insert_fallback((100, 0), &overwritten)
        );
        let front = pairs(10_001);
        assert_eq!(
            candidate.insert((0, 0), &front),
            fallback.bench_insert_fallback((0, 0), &front)
        );
        let out_of_order = pairs(10_001);
        assert_eq!(
            candidate.insert((150, 1), &out_of_order),
            fallback.bench_insert_fallback((150, 1), &out_of_order)
        );
        assert_same(&candidate, &fallback);

        // Removing every entry leaves an empty node map; the next append must rebuild the exact
        // first-node layout rather than assuming a surviving tail node.
        let ids: Vec<(u64, u64)> = candidate.iter().map(|(id, _)| *id).collect();
        for id in ids {
            assert_eq!(candidate.remove(id), fallback.remove(id));
        }
        assert!(candidate.is_empty());
        let after_empty = pairs(20_000);
        assert_eq!(
            candidate.insert((500, 0), &after_empty),
            fallback.bench_insert_fallback((500, 0), &after_empty)
        );
        assert_same(&candidate, &fallback);
    }

    #[test]
    fn packed_stream_tail_direct_range_matches_completed_node_reference_haws3() {
        use std::ops::Bound::{Excluded, Included, Unbounded};

        let mut log = PackedStreamLog::new();
        for sequence in 1..=250_u64 {
            let fields = [(b"field".to_vec(), sequence.to_string().into_bytes())];
            assert!(!log.insert((1, sequence), &fields));
        }

        let bounds = [
            (Included((1, 201)), Unbounded),
            (Excluded((1, 201)), Unbounded),
            (Included((1, 225)), Included((1, 240))),
            (Excluded((1, 250)), Unbounded),
            (Included((1, 151)), Included((1, 225))),
            (Unbounded, Included((1, 8))),
        ];
        for bounds in bounds {
            let candidate = log
                .range(bounds)
                .map(|(id, fields)| (*id, fields.to_pairs()))
                .collect::<Vec<_>>();
            let reference = log
                .bench_range_completed_node_reference(bounds)
                .map(|(id, fields)| (*id, fields.to_pairs()))
                .collect::<Vec<_>>();
            assert_eq!(candidate, reference, "forward bounds {bounds:?}");

            let candidate_rev = log
                .range(bounds)
                .rev()
                .map(|(id, fields)| (*id, fields.to_pairs()))
                .collect::<Vec<_>>();
            let reference_rev = log
                .bench_range_completed_node_reference(bounds)
                .rev()
                .map(|(id, fields)| (*id, fields.to_pairs()))
                .collect::<Vec<_>>();
            assert_eq!(candidate_rev, reference_rev, "reverse bounds {bounds:?}");
        }
    }

    #[test]
    fn packed_stream_head_bound_skips_tail_with_reference_parity_y8d44() {
        use std::ops::Bound::{Excluded, Included, Unbounded};

        let mut log = PackedStreamLog::new();
        for sequence in 1..=250_u64 {
            let fields = [(b"field".to_vec(), sequence.to_string().into_bytes())];
            assert!(!log.insert((1, sequence), &fields));
        }

        let bounds = [
            (Unbounded, Included((1, 200))),
            (Unbounded, Excluded((1, 201))),
            (Included((1, 150)), Included((1, 175))),
            (Excluded((1, 175)), Excluded((1, 201))),
            (Unbounded, Included((1, 201))),
            (Unbounded, Excluded((1, 202))),
            (Included((1, 190)), Included((1, 225))),
            (Included((1, 201)), Unbounded),
        ];
        for bounds in bounds {
            let candidate = log
                .range(bounds)
                .map(|(id, fields)| (*id, fields.to_pairs()))
                .collect::<Vec<_>>();
            let reference = log
                .bench_range_completed_node_reference(bounds)
                .map(|(id, fields)| (*id, fields.to_pairs()))
                .collect::<Vec<_>>();
            assert_eq!(candidate, reference, "forward bounds {bounds:?}");

            let candidate_rev = log
                .range(bounds)
                .rev()
                .map(|(id, fields)| (*id, fields.to_pairs()))
                .collect::<Vec<_>>();
            let reference_rev = log
                .bench_range_completed_node_reference(bounds)
                .rev()
                .map(|(id, fields)| (*id, fields.to_pairs()))
                .collect::<Vec<_>>();
            assert_eq!(candidate_rev, reference_rev, "reverse bounds {bounds:?}");
        }
    }

    use indexmap::{IndexMap, IndexSet};
    use proptest::prelude::*;
    use std::collections::VecDeque;

    /// (frankenredis-ym6ih) A/B micro-bench isolating the per-delete work that the
    /// slot back-pointer + `lookup_slot` + value-free `delete` removed. Builds an
    /// identical large hashtable-range map, then deletes every field two ways:
    /// the pre-optimization `swap_remove_legacy` (3 probes + 2 allocs/delete) vs
    /// the new `delete` (1 probe, 0 owned allocs). Both share the same
    /// `maybe_compact`, so the wall-clock delta is pure per-op savings. Ignored by
    /// default (timing); run with `--ignored --nocapture`.
    #[test]
    #[ignore]
    fn swap_remove_perf_legacy_vs_new_ym6ih() {
        use std::time::Instant;
        const N: usize = 300_000;
        let build = || {
            let mut m = CompactFieldMap::new();
            for i in 0..N {
                let f = format!("field:{i:012}");
                m.insert(f.as_bytes(), b"v");
            }
            m
        };
        // Distinct, shuffled-ish delete order (every field hit once, present).
        let order: Vec<Vec<u8>> = (0..N)
            .map(|i| format!("field:{:012}", (i.wrapping_mul(2_654_435_761)) % N).into_bytes())
            .collect();
        // Dedup so each field is deleted exactly once (multiplicative hash collisions).
        let mut seen = std::collections::HashSet::new();
        let dels: Vec<&[u8]> = order
            .iter()
            .filter(|f| seen.insert((*f).clone()))
            .map(|f| f.as_slice())
            .collect();

        let mut legacy = build();
        let t0 = Instant::now();
        let mut lc = 0u64;
        for f in &dels {
            if legacy.swap_remove_legacy(f).is_some() {
                lc += 1;
            }
        }
        let legacy_ns = t0.elapsed().as_nanos();

        let mut newm = build();
        let t1 = Instant::now();
        let mut nc = 0u64;
        for f in &dels {
            if newm.delete(f) {
                nc += 1;
            }
        }
        let new_ns = t1.elapsed().as_nanos();

        assert_eq!(lc, nc, "both paths must remove the same field count");
        assert_eq!(legacy.len(), newm.len(), "same residual size");
        let speedup = legacy_ns as f64 / new_ns as f64;
        eprintln!(
            "[ym6ih] CompactFieldMap delete {} fields: legacy={:.2}ms new={:.2}ms  speedup={:.3}x  ({:.0}ns vs {:.0}ns per delete)",
            nc,
            legacy_ns as f64 / 1e6,
            new_ns as f64 / 1e6,
            speedup,
            legacy_ns as f64 / nc as f64,
            new_ns as f64 / nc as f64,
        );
        assert!(
            new_ns as f64 <= legacy_ns as f64 * 0.95,
            "new delete must be at least 5% faster than legacy (got {speedup:.3}x)"
        );
    }

    #[test]
    fn compact_str_set_matches_indexset_under_random_ops_ideww() {
        // CompactStrSet must be a byte-for-byte drop-in for the IndexSet<member>
        // backing GenericSet::Hash: same returns + insertion-order iteration +
        // positional access across insert/contains/get_index/shift_remove
        // [order-preserving] / swap_remove [unordered] / swap_remove_index / retain.
        let mut rng: u64 = 0xD1B54A32D192ED03;
        let mut next = || {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            rng
        };
        let key = |n: u64| format!("member_{}", n % 50).into_bytes();
        let mut c = CompactStrSet::new();
        let mut o: IndexSet<Vec<u8>, foldhash::quality::RandomState> =
            IndexSet::with_hasher(foldhash::quality::RandomState::default());
        let check = |c: &CompactStrSet, o: &IndexSet<Vec<u8>, _>| {
            assert_eq!(c.len(), o.len());
            let ci: Vec<Vec<u8>> = c.iter().map(<[u8]>::to_vec).collect();
            let oi: Vec<Vec<u8>> = o.iter().cloned().collect();
            assert_eq!(ci, oi, "iteration order");
            for i in 0..o.len() {
                assert_eq!(c.get_index(i).map(<[u8]>::to_vec), o.get_index(i).cloned());
            }
        };
        for _ in 0..20_000 {
            let r = next();
            let m = key(r);
            match r % 12 {
                0..=4 => assert_eq!(c.insert(&m), o.insert(m.clone()), "insert"),
                5 => assert_eq!(c.contains(&m), o.contains(&m[..]), "contains"),
                6 => assert_eq!(c.shift_remove(&m), o.shift_remove(&m[..]), "shift_remove"),
                7 => assert_eq!(c.swap_remove(&m), o.swap_remove(&m[..]), "swap_remove"),
                8 => {
                    let idx = (next() as usize) % (o.len() + 1);
                    assert_eq!(
                        c.swap_remove_index(idx),
                        o.swap_remove_index(idx),
                        "swap_remove_index"
                    );
                }
                9 => {
                    let keep = next() % 3;
                    c.retain(|x| x.last().copied().unwrap_or(0) as u64 % 3 != keep);
                    o.retain(|x| x.last().copied().unwrap_or(0) as u64 % 3 != keep);
                }
                _ => {
                    let idx = (next() as usize) % (o.len() + 1);
                    assert_eq!(
                        c.get_index(idx).map(<[u8]>::to_vec),
                        o.get_index(idx).cloned()
                    );
                }
            }
            check(&c, &o);
        }
    }

    #[test]
    fn compact_field_map_matches_indexmap_under_random_ops_ideww() {
        // CompactFieldMap must be a byte-for-byte drop-in for the
        // IndexMap<field,value> backing HashFieldMap::Hash: same returns, same
        // insertion-order iteration, same positional access, across a long
        // randomized op stream (insert incl. updates, get, contains, get_index,
        // shift_remove [order-preserving], swap_remove [unordered]).
        let mut rng: u64 = 0x9E3779B97F4A7C15;
        let mut next = || {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            rng
        };
        // Small key space to force collisions / updates / re-inserts.
        let key = |n: u64| format!("field_{}", n % 40).into_bytes();
        let val = |n: u64| format!("value_data_{}", n).into_bytes();

        let mut c = CompactFieldMap::new();
        let mut o: IndexMap<Vec<u8>, Vec<u8>, foldhash::quality::RandomState> =
            IndexMap::with_hasher(foldhash::quality::RandomState::default());

        let check = |c: &CompactFieldMap, o: &IndexMap<Vec<u8>, Vec<u8>, _>| {
            assert_eq!(c.len(), o.len(), "len");
            let ci: Vec<(Vec<u8>, Vec<u8>)> =
                c.iter().map(|(k, v)| (k.to_vec(), v.to_vec())).collect();
            let oi: Vec<(Vec<u8>, Vec<u8>)> =
                o.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
            assert_eq!(ci, oi, "iteration order/content");
            for i in 0..o.len() {
                let cp = c.get_index(i).map(|(k, v)| (k.to_vec(), v.to_vec()));
                let op = o.get_index(i).map(|(k, v)| (k.clone(), v.clone()));
                assert_eq!(cp, op, "get_index({i})");
            }
        };

        for _ in 0..20_000 {
            let r = next();
            let k = key(r);
            match r % 11 {
                0..=4 => {
                    let v = val(next());
                    assert_eq!(c.insert(&k, &v), o.insert(k.clone(), v.clone()), "insert");
                }
                5 => assert_eq!(c.get(&k).map(<[u8]>::to_vec), o.get(&k).cloned(), "get"),
                6 => assert_eq!(c.contains_key(&k), o.contains_key(&k), "contains"),
                7 => assert_eq!(c.shift_remove(&k), o.shift_remove(&k), "shift_remove"),
                8 => assert_eq!(c.swap_remove(&k), o.swap_remove(&k), "swap_remove"),
                9 => {
                    let v = val(next());
                    let was_new = !o.contains_key(&k);
                    assert_eq!(c.insert_borrowed(&k, &v), was_new, "insert_borrowed");
                    o.insert(k.clone(), v);
                }
                _ => {
                    let idx = (next() as usize) % (o.len() + 1);
                    let cp = c.get_index(idx).map(|(k, v)| (k.to_vec(), v.to_vec()));
                    let op = o.get_index(idx).map(|(k, v)| (k.clone(), v.clone()));
                    assert_eq!(cp, op, "get_index");
                }
            }
            check(&c, &o);
        }
        assert!(!c.is_empty(), "expected a non-trivial residual map");
    }

    #[test]
    fn write_varint_fast_path_is_byte_identical_and_round_trips() {
        // (frankenredis-33832) The FAST arm must be a pure speedup: identical bytes
        // for EVERY input, not just the short ones it special-cases. Compared against
        // the prior loop in the same binary via `bench_write_varint`, rather than the
        // test re-implementing the encoder — a test whose oracle is a copy of the
        // code under test proves nothing.
        let mut cases: Vec<usize> = (0..1000).collect();
        cases.extend([
            0x7f,   // last single-byte value
            0x80,   // first two-byte value
            0x3fff, // last two-byte value
            0x4000, // first three-byte value
            0x1f_ffff,
            0x20_0000,
            usize::MAX / 2,
            usize::MAX,
        ]);

        let mut saw_single = 0_u32;
        let mut saw_multi = 0_u32;
        for n in cases {
            let mut fast = Vec::with_capacity(10);
            super::write_varint_impl::<true, false>(&mut fast, n);
            let mut slow = Vec::with_capacity(10);
            super::write_varint_impl::<false, false>(&mut slow, n);
            assert_eq!(fast, slow, "encoding diverged for {n}");

            // The WIDE instantiation adds a two-byte arm for the stream field index
            // and must encode identically to both of the above for EVERY input.
            let mut wide = Vec::with_capacity(10);
            super::write_varint_impl::<true, true>(&mut wide, n);
            assert_eq!(wide, slow, "wide encoding diverged for {n}");

            // And it must still decode back to `n`, so a change making BOTH arms
            // wrong in the same way cannot pass.
            let (decoded, consumed) = super::read_varint(&fast, 0);
            assert_eq!(decoded, n, "round-trip value for {n}");
            assert_eq!(consumed, fast.len(), "round-trip consumed length for {n}");

            if fast.len() == 1 {
                saw_single += 1;
            } else {
                saw_multi += 1;
            }
        }
        // Both sides of the new branch must actually have been exercised, or the
        // comparison above is vacuous on one of them.
        assert!(
            saw_single > 100 && saw_multi > 100,
            "corpus did not exercise both paths: {saw_single} single-byte, {saw_multi} multi-byte"
        );
    }

    #[test]
    fn append_known_absent_matches_insert_for_unique_pairs_33832() {
        // (frankenredis-33832) `from_unique_pairs_borrowed` now places fields with
        // `append_known_absent`, which SKIPS the existence probe on the strength of
        // that function's documented no-duplicate-fields contract. This pins the
        // claim that makes the skip legal: for unique input the resulting map must be
        // indistinguishable from one built with the probing `insert`.
        //
        // Sized past PACKED_MAX_ENTRIES so the builder takes the CompactFieldMap
        // branch — below the threshold it builds a PackedStrMap and this path never
        // runs, which is exactly why the earlier 40-field measurement could not see
        // this lever at all.
        let owned: Vec<(Vec<u8>, Vec<u8>)> = (0..200u32)
            .map(|i| {
                (
                    format!("field:{i}").into_bytes(),
                    format!("value:{i}:padding").into_bytes(),
                )
            })
            .collect();
        let pairs: Vec<(&[u8], &[u8])> = owned
            .iter()
            .map(|(f, v)| (f.as_slice(), v.as_slice()))
            .collect();

        let built = HashFieldMap::from_unique_pairs_borrowed(&pairs);
        let mut reference = CompactFieldMap::with_capacity(pairs.len(), 0);
        for (field, value) in &pairs {
            reference.insert(field, value);
        }

        assert_eq!(built.len(), reference.len(), "entry count diverged");
        assert_eq!(
            built.len(),
            200,
            "expected the hashtable branch, not packed"
        );
        // Iteration order is observable (HRANDFIELD, HGETALL), so compare it.
        let built_entries: Vec<(Vec<u8>, Vec<u8>)> = built
            .iter()
            .map(|(f, v)| (f.to_vec(), v.to_vec()))
            .collect();
        let reference_entries: Vec<(Vec<u8>, Vec<u8>)> = reference
            .iter()
            .map(|(f, v)| (f.to_vec(), v.to_vec()))
            .collect();
        assert_eq!(built_entries, reference_entries, "iteration order diverged");
        // And every field must still be findable through the slot table, which is
        // what a mis-placed slot would break while leaving iteration intact.
        for (field, value) in &pairs {
            assert_eq!(
                built.get(field),
                Some(*value),
                "lookup failed for {:?}",
                String::from_utf8_lossy(field)
            );
        }
        assert_eq!(built.get(b"field:absent".as_slice()), None);
    }

    #[test]
    fn compact_field_map_borrowed_overwrite_reuses_same_size_slot_ohsk5() {
        let mut map = CompactFieldMap::new();
        assert_eq!(map.insert(b"field", b"aaaa"), None);
        let one_record_len = map.buf.len();

        assert!(!map.insert_borrowed(b"field", b"bbbb"));
        assert_eq!(map.get(b"field"), Some(&b"bbbb"[..]));
        assert_eq!(map.len(), 1);
        assert_eq!(map.buf.len(), one_record_len);
        assert_eq!(map.dead, 0);

        assert_eq!(map.insert(b"field", b"cccc"), Some(b"bbbb".to_vec()));
        assert_eq!(map.get(b"field"), Some(&b"cccc"[..]));
        assert_eq!(map.buf.len(), one_record_len);
        assert_eq!(map.dead, 0);

        assert!(!map.insert_borrowed(b"field", b"longer-value"));
        assert_eq!(map.get(b"field"), Some(&b"longer-value"[..]));
        assert_eq!(map.len(), 1);
        assert!(map.buf.len() > one_record_len);

        assert!(map.insert_borrowed(b"other", b"zzzz"));
        let got: Vec<(Vec<u8>, Vec<u8>)> =
            map.iter().map(|(k, v)| (k.to_vec(), v.to_vec())).collect();
        assert_eq!(
            got,
            vec![
                (b"field".to_vec(), b"longer-value".to_vec()),
                (b"other".to_vec(), b"zzzz".to_vec()),
            ]
        );
    }

    #[test]
    fn insert_dedup_order_contains() {
        let mut s = PackedStrSet::new();
        assert!(s.insert(b"alpha"));
        assert!(s.insert(b"beta"));
        assert!(s.insert(b"gamma"));
        assert!(!s.insert(b"beta")); // dup
        assert_eq!(s.len(), 3);
        let got: Vec<&[u8]> = s.iter().collect();
        assert_eq!(got, vec![&b"alpha"[..], b"beta", b"gamma"]);
        assert!(s.contains(b"alpha"));
        assert!(!s.contains(b"delta"));
    }

    #[test]
    fn remove_preserves_order() {
        let mut s = PackedStrSet::new();
        for m in [&b"a"[..], b"b", b"c", b"d"] {
            s.insert(m);
        }
        assert!(s.remove(b"b"));
        assert!(!s.remove(b"b")); // already gone
        assert_eq!(s.len(), 3);
        let got: Vec<&[u8]> = s.iter().collect();
        assert_eq!(got, vec![&b"a"[..], b"c", b"d"]);
        assert!(s.remove(b"a")); // remove head
        assert!(s.remove(b"d")); // remove tail
        assert_eq!(s.iter().collect::<Vec<_>>(), vec![&b"c"[..]]);
    }

    #[test]
    fn empty_member_and_varint_boundaries() {
        let mut s = PackedStrSet::new();
        // empty member, and lengths straddling the 1-byte varint boundary (128)
        let big127 = vec![b'x'; 127];
        let big128 = vec![b'y'; 128];
        let big1000 = vec![b'z'; 1000];
        assert!(s.insert(b""));
        assert!(s.insert(&big127));
        assert!(s.insert(&big128));
        assert!(s.insert(&big1000));
        assert_eq!(s.len(), 4);
        assert!(s.contains(b""));
        assert!(s.contains(&big127));
        assert!(s.contains(&big128));
        assert!(s.contains(&big1000));
        let got: Vec<&[u8]> = s.iter().collect();
        assert_eq!(got, vec![&b""[..], &big127, &big128, &big1000]);
    }

    #[test]
    fn generic_hash_set_inline_members_preserve_indexset_semantics() {
        let mut s = super::GenericSet::with_capacity_and_hasher(
            PACKED_MAX_ENTRIES + 1,
            foldhash::quality::RandomState::default(),
        );
        let long = b"abcdefghijklmnopqrstuvwxyz0123456789".to_vec();

        assert!(s.insert_borrowed(b"alpha"));
        assert!(s.insert_borrowed(b"beta"));
        assert!(s.insert_borrowed(&long));
        assert!(!s.insert_borrowed(b"alpha"));
        assert_eq!(s.len(), 3);
        assert!(s.contains(b"alpha"));
        assert!(s.contains(&long));
        assert!(!s.contains(b"delta"));
        assert_eq!(
            s.iter().collect::<Vec<_>>(),
            vec![&b"alpha"[..], &b"beta"[..], long.as_slice()]
        );
        assert_eq!(s.get_index(1), Some(&b"beta"[..]));

        assert!(s.shift_remove(b"beta"));
        assert!(!s.shift_remove(b"beta"));
        assert_eq!(
            s.clone().into_iter().collect::<Vec<_>>(),
            vec![b"alpha".to_vec(), long.clone()]
        );
        assert_eq!(s.pop_index(0), Some(b"alpha".to_vec()));
        assert_eq!(s.into_iter().collect::<Vec<_>>(), vec![long]);
    }

    #[test]
    fn hash_field_map_from_unique_pairs_matches_insert_loop_qxfmr() {
        use super::{HashFieldMap, PACKED_MAX_VALUE};
        let big = vec![b'x'; PACKED_MAX_VALUE + 1];
        let atcap = vec![b'y'; PACKED_MAX_VALUE];
        let cases: Vec<Vec<(Vec<u8>, Vec<u8>)>> = vec![
            vec![],
            (0..1)
                .map(|i| (format!("f{i}").into_bytes(), format!("v{i}").into_bytes()))
                .collect(),
            // Packed boundary: exactly PACKED_MAX_ENTRIES stays Packed.
            (0..PACKED_MAX_ENTRIES)
                .map(|i| (format!("f{i}").into_bytes(), format!("v{i}").into_bytes()))
                .collect(),
            // One past the boundary promotes to Hash.
            (0..=PACKED_MAX_ENTRIES)
                .map(|i| (format!("f{i}").into_bytes(), format!("v{i}").into_bytes()))
                .collect(),
            (0..300)
                .map(|i| (format!("f{i}").into_bytes(), format!("v{i}").into_bytes()))
                .collect(),
            // Value == PACKED_MAX_VALUE stays Packed; one over promotes.
            vec![
                (b"f".to_vec(), atcap.clone()),
                (b"g".to_vec(), b"y".to_vec()),
            ],
            vec![(b"f".to_vec(), big.clone()), (b"g".to_vec(), b"y".to_vec())],
            // Oversize field promotes.
            vec![(big.clone(), b"v".to_vec())],
            // Binary field/value with NUL, CR/LF, high bytes.
            vec![
                (b"f\x00\xff".to_vec(), b"v\r\n\x00".to_vec()),
                (b"g".to_vec(), b"\xfe".to_vec()),
            ],
        ];
        for pairs in cases {
            let mut loop_map = HashFieldMap::default();
            for (f, v) in &pairs {
                loop_map.insert(f.clone(), v.clone());
            }
            let bulk_map = HashFieldMap::from_unique_pairs(pairs.clone());
            // Same encoding variant (Packed vs Hash) — observable via OBJECT
            // ENCODING and the internal repr the incremental path would reach.
            assert_eq!(
                loop_map.is_hash(),
                bulk_map.is_hash(),
                "variant mismatch for {} pairs",
                pairs.len()
            );
            // Same length and same INSERTION-ORDER iteration (HGETALL/HKEYS).
            assert_eq!(loop_map.len(), bulk_map.len());
            let loop_iter: Vec<(Vec<u8>, Vec<u8>)> = loop_map
                .iter()
                .map(|(f, v)| (f.to_vec(), v.to_vec()))
                .collect();
            let bulk_iter: Vec<(Vec<u8>, Vec<u8>)> = bulk_map
                .iter()
                .map(|(f, v)| (f.to_vec(), v.to_vec()))
                .collect();
            assert_eq!(loop_iter, bulk_iter, "iteration mismatch");
            // Every field resolves to its value.
            for (f, v) in &pairs {
                assert_eq!(bulk_map.get(f), Some(v.as_slice()));
            }
        }
    }

    #[test]
    fn generic_set_from_unique_str_members_matches_insert_loop_saddbulk() {
        use super::{GenericSet, PACKED_MAX_VALUE};
        let big = vec![b'x'; PACKED_MAX_VALUE + 1];
        let atcap = vec![b'y'; PACKED_MAX_VALUE];
        let cases: Vec<Vec<Vec<u8>>> = vec![
            vec![b"a".to_vec()],
            // Packed boundary: exactly PACKED_MAX_ENTRIES stays Packed.
            (0..PACKED_MAX_ENTRIES)
                .map(|i| format!("m{i}").into_bytes())
                .collect(),
            // One past the boundary promotes to Hash.
            (0..=PACKED_MAX_ENTRIES)
                .map(|i| format!("m{i}").into_bytes())
                .collect(),
            (0..400).map(|i| format!("m{i}").into_bytes()).collect(),
            // Member == PACKED_MAX_VALUE stays Packed; one over promotes to Hash.
            vec![atcap.clone(), b"z".to_vec()],
            vec![big.clone(), b"z".to_vec()],
            // Binary members with NUL, CR/LF, high bytes.
            vec![b"m\x00\xff".to_vec(), b"n\r\n".to_vec(), b"\xfe".to_vec()],
        ];
        for members in cases {
            // Reference: incremental borrowed inserts from an empty generic set,
            // exactly what SADD's fresh-key loop reaches once it is generic.
            let mut loop_set = GenericSet::default();
            for m in &members {
                loop_set.insert_borrowed(m);
            }
            let bulk_set = GenericSet::from_unique_str_members(&members);
            // `GenericSet` is a wrapper now, so `discriminant` would compare the
            // WRAPPER's shape (always Ready here) and pass vacuously. Compare the
            // storage tier, which is what this assertion was ever about.
            assert_eq!(
                loop_set.is_packed_storage(),
                bulk_set.is_packed_storage(),
                "variant mismatch for {} members",
                members.len()
            );
            assert_eq!(loop_set.len(), bulk_set.len());
            let loop_iter: Vec<Vec<u8>> = loop_set.iter().map(<[u8]>::to_vec).collect();
            let bulk_iter: Vec<Vec<u8>> = bulk_set.iter().map(<[u8]>::to_vec).collect();
            assert_eq!(loop_iter, bulk_iter, "iteration mismatch");
            for m in &members {
                assert!(bulk_set.contains(m));
            }
        }
    }

    #[test]
    fn generic_packed_set_retain_keeps_unique_survivors_in_order() {
        use super::GenericSet;

        let mut set = GenericSet::default();
        for member in [b"alpha".as_slice(), b"beta", b"gamma", b"delta"] {
            assert!(set.insert_borrowed(member));
        }

        set.retain(|member| member == b"beta" || member == b"delta");

        assert_eq!(set.len(), 2);
        assert_eq!(
            set.iter().collect::<Vec<_>>(),
            vec![b"beta".as_slice(), b"delta"]
        );
        assert!(set.contains(b"beta"));
        assert!(set.contains(b"delta"));
        assert!(!set.contains(b"alpha"));
        assert!(!set.contains(b"gamma"));
    }

    #[test]
    fn hash_field_map_inline_hash_bytes_preserve_indexmap_semantics() {
        let mut map = super::HashFieldMap::from_compact_hash(super::CompactFieldMap::new());
        let mut oracle: IndexMap<Vec<u8>, Vec<u8>> = IndexMap::new();
        let long_field = b"abcdefghijklmnopqrstuvwxyz0123456789".to_vec();
        let long_value = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789".to_vec();

        for (field, value) in [
            (b"alpha".to_vec(), b"one".to_vec()),
            (b"beta".to_vec(), b"two".to_vec()),
            (long_field.clone(), long_value.clone()),
        ] {
            assert_eq!(
                map.insert(field.clone(), value.clone()),
                oracle.insert(field, value)
            );
        }

        assert!(!map.insert_borrowed(b"alpha", b"uno".to_vec()));
        oracle.insert(b"alpha".to_vec(), b"uno".to_vec());
        assert!(map.insert_borrowed(b"gamma", b"three".to_vec()));
        oracle.insert(b"gamma".to_vec(), b"three".to_vec());

        for (field, value) in &oracle {
            assert_eq!(map.get(field), Some(value.as_slice()));
            assert!(map.contains_key(field));
        }
        assert_eq!(map.get(b"missing"), None);
        assert!(!map.contains_key(b"missing"));
        assert_eq!(map.get_index(1), Some((&b"beta"[..], &b"two"[..])));

        let map_items: Vec<(Vec<u8>, Vec<u8>)> = map
            .iter()
            .map(|(field, value)| (field.to_vec(), value.to_vec()))
            .collect();
        let oracle_items: Vec<(Vec<u8>, Vec<u8>)> = oracle
            .iter()
            .map(|(field, value)| (field.clone(), value.clone()))
            .collect();
        assert_eq!(map_items, oracle_items);

        assert_eq!(map.shift_remove(b"beta"), oracle.shift_remove(&b"beta"[..]));
        assert_eq!(
            map.swap_remove(&long_field),
            oracle.swap_remove(&long_field)
        );
        let map_items: Vec<(Vec<u8>, Vec<u8>)> = map
            .iter()
            .map(|(field, value)| (field.to_vec(), value.to_vec()))
            .collect();
        let oracle_items: Vec<(Vec<u8>, Vec<u8>)> = oracle
            .iter()
            .map(|(field, value)| (field.clone(), value.clone()))
            .collect();
        assert_eq!(map_items, oracle_items);
    }

    proptest! {
        /// PackedStrSet must behave EXACTLY like an insertion-ordered IndexSet
        /// under an arbitrary op stream: same membership, same length, same
        /// iteration order. This is the isomorphism the SetValue wiring relies on.
        #[test]
        fn equivalent_to_indexset(ops in proptest::collection::vec(
            (any::<bool>(), proptest::collection::vec(0u8..4, 0..5)), 0..300)) {
            let mut packed = PackedStrSet::new();
            let mut oracle: IndexSet<Vec<u8>> = IndexSet::new();
            for (is_insert, member) in ops {
                if is_insert {
                    let a = packed.insert(&member);
                    let b = oracle.insert(member.clone());
                    prop_assert_eq!(a, b);
                } else {
                    let a = packed.remove(&member);
                    let b = oracle.shift_remove(&member);
                    prop_assert_eq!(a, b);
                }
                prop_assert_eq!(packed.len(), oracle.len());
                prop_assert_eq!(packed.contains(&member), oracle.contains(&member[..]));
                let p: Vec<&[u8]> = packed.iter().collect();
                let o: Vec<&[u8]> = oracle.iter().map(|v| v.as_slice()).collect();
                prop_assert_eq!(p, o);
            }
        }

        /// PackedStrMap must behave EXACTLY like an insertion-ordered IndexMap:
        /// insert returns the previous value AND keeps the field's position on
        /// update, get/contains/len/shift_remove match, and iteration order is
        /// identical. The isomorphism the HashFieldMap wiring relies on.
        #[test]
        fn map_equivalent_to_indexmap(ops in proptest::collection::vec(
            (0u8..4, proptest::collection::vec(0u8..3, 0..4), proptest::collection::vec(0u8..9, 0..4)),
            0..300)) {
            let mut packed = PackedStrMap::new();
            let mut oracle: IndexMap<Vec<u8>, Vec<u8>> = IndexMap::new();
            for (op, field, value) in ops {
                match op {
                    0 => {
                        let a = packed.insert(field.clone(), value.clone());
                        let b = oracle.insert(field.clone(), value.clone());
                        prop_assert_eq!(a, b);
                    }
                    1 => {
                        let a = packed.shift_remove(&field);
                        let b = oracle.shift_remove(&field);
                        prop_assert_eq!(a, b);
                    }
                    2 => {
                        prop_assert_eq!(packed.get(&field), oracle.get(&field[..]).map(|v| v.as_slice()));
                        prop_assert_eq!(packed.contains_key(&field), oracle.contains_key(&field[..]));
                    }
                    _ => {
                        let a = packed.insert_borrowed(&field, value.clone());
                        let b = !oracle.contains_key(&field[..]);
                        oracle.insert(field.clone(), value.clone());
                        prop_assert_eq!(a, b);
                    }
                }
                prop_assert_eq!(packed.get(&field), oracle.get(&field[..]).map(|v| v.as_slice()));
                prop_assert_eq!(packed.contains_key(&field), oracle.contains_key(&field[..]));
                prop_assert_eq!(packed.len(), oracle.len());
                let p: Vec<(&[u8], &[u8])> = packed.iter().collect();
                let o: Vec<(&[u8], &[u8])> =
                    oracle.iter().map(|(k, v)| (k.as_slice(), v.as_slice())).collect();
                prop_assert_eq!(p, o);
            }
        }
    }

    #[test]
    fn list_basic_ops_and_order() {
        let mut l = PackedList::new();
        l.push_back(b"b");
        l.push_back(b"c");
        l.push_front(b"a");
        assert_eq!(l.iter().collect::<Vec<_>>(), vec![&b"a"[..], b"b", b"c"]);
        assert_eq!(l.get(1), Some(&b"b"[..]));
        assert!(l.set(1, b"BBBBB")); // value-length change
        assert_eq!(l.get(1), Some(&b"BBBBB"[..]));
        l.insert(1, b"x"); // before index 1
        assert_eq!(
            l.iter().collect::<Vec<_>>(),
            vec![&b"a"[..], b"x", b"BBBBB", b"c"]
        );
        assert_eq!(l.remove(0), Some(b"a".to_vec()));
        assert_eq!(l.pop_back(), Some(b"c".to_vec()));
        assert_eq!(l.pop_front(), Some(b"x".to_vec()));
        assert_eq!(l.iter().collect::<Vec<_>>(), vec![&b"BBBBB"[..]]);
        assert_eq!(l.len(), 1);
    }

    fn list_test_value(idx: usize) -> Vec<u8> {
        idx.to_ne_bytes().to_vec()
    }

    #[test]
    fn list_value_clone_shares_large_deque_until_mutation() {
        let mut source = ListValue::default();
        for idx in 0..2_000 {
            source.push_back(list_test_value(idx));
        }

        let mut copy = source.clone();
        let (source_deque, copy_deque) = match (
            source.full_ref().map(|f| f.repr()),
            copy.full_ref().map(|f| f.repr()),
        ) {
            (Some(ListRepr::Deque(source_deque)), Some(ListRepr::Deque(copy_deque))) => {
                (source_deque, copy_deque)
            }
            _ => {
                unreachable!("large list must promote to deque storage");
            }
        };
        assert!(std::sync::Arc::ptr_eq(source_deque, copy_deque));

        assert!(copy.set(0, b"changed".to_vec()));
        let zero = list_test_value(0);
        assert_eq!(source.get(0), Some(zero.as_slice()));
        assert_eq!(copy.get(0), Some(&b"changed"[..]));

        let (source_deque, copy_deque) = match (
            source.full_ref().map(|f| f.repr()),
            copy.full_ref().map(|f| f.repr()),
        ) {
            (Some(ListRepr::Deque(source_deque)), Some(ListRepr::Deque(copy_deque))) => {
                (source_deque, copy_deque)
            }
            _ => {
                unreachable!("large list must stay in deque storage");
            }
        };
        assert!(!std::sync::Arc::ptr_eq(source_deque, copy_deque));
        match (
            source_deque.chunks.front(),
            copy_deque.chunks.front(),
            source_deque.chunks.get(1),
            copy_deque.chunks.get(1),
        ) {
            (Some(source_front), Some(copy_front), Some(source_tail), Some(copy_tail)) => {
                // (frankenredis-99fwc) The first chunk crossed Redis's quicklist
                // node boundary and was sealed when the second chunk started, so
                // the untouched source front is `Listpack`; `copy.set(0)`
                // mutated element 0, re-materializing the copy's front back to
                // `Owned`. The mutated chunk thus diverged.
                assert!(matches!(source_front, ListChunk::Listpack { .. }));
                let ListChunk::Owned {
                    elems: _copy_front, ..
                } = copy_front
                else {
                    unreachable!("the mutated copy's front chunk re-materializes to owned");
                };
                // The untouched tail remains shared in whichever representation
                // quicklist-boundary sealing chose for that chunk.
                match (source_tail, copy_tail) {
                    (
                        ListChunk::Owned {
                            elems: source_tail, ..
                        },
                        ListChunk::Owned {
                            elems: copy_tail, ..
                        },
                    ) => assert!(std::sync::Arc::ptr_eq(source_tail, copy_tail)),
                    (
                        ListChunk::Listpack {
                            bytes: source_bytes,
                            entries: source_entries,
                            integer_bytes: source_integer_bytes,
                        },
                        ListChunk::Listpack {
                            bytes: copy_bytes,
                            entries: copy_entries,
                            integer_bytes: copy_integer_bytes,
                        },
                    ) => {
                        assert!(std::sync::Arc::ptr_eq(source_bytes, copy_bytes));
                        assert!(std::sync::Arc::ptr_eq(source_entries, copy_entries));
                        assert!(std::sync::Arc::ptr_eq(
                            source_integer_bytes,
                            copy_integer_bytes
                        ));
                    }
                    _ => {
                        unreachable!("untouched tail chunks must retain shared representation");
                    }
                }
            }
            _ => {
                unreachable!("large deque must split on Redis quicklist node boundaries");
            }
        }
    }

    #[test]
    fn list_value_cow_mutations_preserve_independent_order() {
        let mut left = ListValue::default();
        let original_len = PACKED_MAX_ENTRIES + 1;
        for idx in 0..original_len {
            left.push_back(list_test_value(idx));
        }
        let mut right = left.clone();

        assert_eq!(left.pop_front(), Some(list_test_value(0)));
        right.push_front(b"prefix__".to_vec());
        right.push_back(b"suffix__".to_vec());

        let one = list_test_value(1);
        assert_eq!(left.get(0), Some(one.as_slice()));
        assert_eq!(right.get(0), Some(&b"prefix__"[..]));
        assert_eq!(right.get(right.len() - 1), Some(&b"suffix__"[..]));
        assert_eq!(left.len(), original_len - 1);
        assert_eq!(right.len(), original_len + 2);
    }

    #[test]
    fn packed_list_direct_prepend_matches_splice_reference() {
        let values = [0, 1, 2, 63, 64, 127, 128, 255, 16_383, 16_384].map(|len| {
            (0..len)
                .map(|idx| u8::try_from(idx % 251).expect("modulo result fits u8"))
                .collect::<Vec<_>>()
        });
        let mut direct = PackedList::new();
        let mut splice = PackedList::new();
        for value in values {
            direct.push_front(&value);
            splice.push_front_splice_bench(&value);
            assert_eq!(direct.buf, splice.buf, "length {}", value.len());
            assert_eq!(direct.len(), splice.len());
        }
    }

    proptest! {
        /// PackedList must behave EXACTLY like a VecDeque<Vec<u8>> under an
        /// arbitrary op stream: same elements in the same order after every
        /// push/pop (both ends), get, set, insert, remove, and retain. This is
        /// the isomorphism the eventual Value::List wiring relies on.
        #[test]
        fn list_equivalent_to_vecdeque(ops in proptest::collection::vec(
            (0u8..7, proptest::collection::vec(0u8..4, 0..4), any::<u8>()), 0..300)) {
            let mut packed = PackedList::new();
            let mut oracle: VecDeque<Vec<u8>> = VecDeque::new();
            for (op, elem, raw_idx) in ops {
                let n = oracle.len();
                let idx = if n == 0 { 0 } else { raw_idx as usize % n };
                match op {
                    0 => { packed.push_back(&elem); oracle.push_back(elem.clone()); }
                    1 => { packed.push_front(&elem); oracle.push_front(elem.clone()); }
                    2 => { prop_assert_eq!(packed.pop_back(), oracle.pop_back()); }
                    3 => { prop_assert_eq!(packed.pop_front(), oracle.pop_front()); }
                    4 => {
                        if n > 0 {
                            prop_assert_eq!(packed.set(idx, &elem), true);
                            oracle[idx] = elem.clone();
                        }
                    }
                    5 => {
                        let ins = if n == 0 { 0 } else { raw_idx as usize % (n + 1) };
                        packed.insert(ins, &elem);
                        oracle.insert(ins, elem.clone());
                    }
                    _ => {
                        if n > 0 {
                            prop_assert_eq!(packed.remove(idx), Some(oracle.remove(idx).unwrap()));
                        }
                    }
                }
                prop_assert_eq!(packed.len(), oracle.len());
                let p: Vec<&[u8]> = packed.iter().collect();
                let o: Vec<&[u8]> = oracle.iter().map(|v| v.as_slice()).collect();
                prop_assert_eq!(p, o);
            }
        }

        /// ListValue's promoted quicklist representation must remain a
        /// front-to-back VecDeque isomorphism after the chunked COW change.
        #[test]
        fn list_value_deque_equivalent_to_vecdeque_after_promotion(ops in proptest::collection::vec(
            (0u8..8, proptest::collection::vec(0u8..4, 0..4), any::<u8>()), 0..240)) {
            let mut list = ListValue::default();
            let mut oracle: VecDeque<Vec<u8>> = VecDeque::new();
            for idx in 0..=PACKED_MAX_ENTRIES {
                let elem = list_test_value(idx);
                list.push_back(elem.clone());
                oracle.push_back(elem);
            }
            prop_assert!(list.is_deque());

            for (op, elem, raw_idx) in ops {
                let n = oracle.len();
                let idx = if n == 0 { 0 } else { raw_idx as usize % n };
                match op {
                    0 => { list.push_back(elem.clone()); oracle.push_back(elem.clone()); }
                    1 => { list.push_front(elem.clone()); oracle.push_front(elem.clone()); }
                    2 => { prop_assert_eq!(list.pop_back(), oracle.pop_back()); }
                    3 => { prop_assert_eq!(list.pop_front(), oracle.pop_front()); }
                    4 => {
                        if n > 0 {
                            prop_assert!(list.set(idx, elem.clone()));
                            oracle[idx] = elem.clone();
                        }
                    }
                    5 => {
                        let ins = if n == 0 { 0 } else { raw_idx as usize % (n + 1) };
                        list.insert(ins, elem.clone());
                        oracle.insert(ins, elem.clone());
                    }
                    6 => {
                        if n > 0 {
                            prop_assert_eq!(list.remove(idx), oracle.remove(idx));
                        }
                    }
                    _ => {
                        let keep_parity = raw_idx & 1;
                        list.retain(|value| {
                            value.first().copied().unwrap_or_default() & 1 == keep_parity
                        });
                        oracle.retain(|value| {
                            value.first().copied().unwrap_or_default() & 1 == keep_parity
                        });
                    }
                }
                prop_assert_eq!(list.len(), oracle.len());
                for check_idx in [0, idx, oracle.len().saturating_sub(1)] {
                    prop_assert_eq!(
                        list.get(check_idx),
                        oracle.get(check_idx).map(Vec::as_slice)
                    );
                }
                let got: Vec<&[u8]> = list.iter().collect();
                let want: Vec<&[u8]> = oracle.iter().map(Vec::as_slice).collect();
                prop_assert_eq!(got, want);
            }
        }
    }

    #[test]
    fn zset_basic_order_score_rank() {
        let mut z = PackedZSet::new();
        assert!(z.insert(b"b", 2.0));
        assert!(z.insert(b"a", 1.0));
        assert!(z.insert(b"c", 2.0)); // tie with b -> ordered by member
        assert!(!z.insert(b"b", 0.5)); // update score, not new; repositions to front
        let pairs: Vec<(&[u8], f64)> = z.iter().collect();
        assert_eq!(pairs, vec![(&b"b"[..], 0.5), (b"a", 1.0), (b"c", 2.0)]);
        assert_eq!(z.get_score(b"a"), Some(1.0));
        assert_eq!(z.get_score(b"zzz"), None);
        assert_eq!(z.rank(b"b"), Some(0));
        assert_eq!(z.rank(b"c"), Some(2));
        assert_eq!(z.rank(b"zzz"), None);
        for member in [b"b".as_slice(), b"a", b"c", b"zzz"] {
            assert_eq!(
                z.rank(member),
                z.rank_impl::<false>(member),
                "member-only rank diverged from score-decoding reference"
            );
            assert_eq!(
                z.rank_with_score(member),
                z.rank_with_score_impl::<false>(member),
                "member-only rank-with-score diverged from score-decoding reference"
            );
        }
        assert!(z.remove(b"a"));
        assert!(!z.remove(b"a"));
        assert_eq!(z.len(), 2);
        // +0.0 and -0.0 are the same score (member tiebreak only).
        let mut z2 = PackedZSet::new();
        z2.insert(b"y", -0.0);
        z2.insert(b"x", 0.0);
        assert_eq!(
            z2.iter().collect::<Vec<_>>(),
            vec![(&b"x"[..], 0.0), (b"y", -0.0)]
        );
    }

    /// (frankenredis-qj6jn) `ListValue::bulk_from_back` must be INDISTINGUISHABLE from
    /// `default()` + `push_back` per element — not merely "a valid list".
    ///
    /// The thing that can silently differ is CHUNK BOUNDARIES, because
    /// `quicklist_packed_nodes` emits one quicklist node per chunk and those nodes are the
    /// DUMP payload. A builder that produced the same ELEMENTS with different chunking would
    /// pass any content check and still change bytes on the wire against the incumbent, so
    /// the node blobs are compared directly, at several `fill` values.
    ///
    /// Sizes straddle every boundary that can move `i*`: `PACKED_MAX_ENTRIES` (128) and
    /// `PACKED_MAX_VALUE` (64), including the case where an over-long element forces an
    /// EARLY promote before the count threshold is reached — which is exactly where a
    /// `min(count_threshold)` slip would show up.
    /// (frankenredis-qj6jn) Routing `ListValue::push_front` through the sized chunk twin must
    /// be OBSERVATIONALLY INERT. The back lever's own row promised this test before the front
    /// pair was taken, because the front is NOT the mechanical mirror of the back: the head
    /// insert clears `rpush_conversion_prefix_len`, which `quicklist_packed_nodes` reads to
    /// reproduce the historical first node after an RPUSH-time listpack conversion — and that
    /// node boundary IS the DUMP payload against the incumbent. A front push that forgot to
    /// clear it, or cleared it at the wrong moment, would still return the right ELEMENTS and
    /// change bytes on the wire.
    ///
    /// So the comparison is against `push_front_reference_qj6jn`, a frozen copy of the
    /// pre-lever code, and it compares NODE BLOBS rather than contents. Every case first
    /// drives a real RPUSH-shaped conversion so `rpush_conversion_prefix_len` is genuinely
    /// non-zero going in — asserted, not assumed, because a case that failed to convert would
    /// make this test pass while exercising nothing.
    #[test]
    fn list_front_sized_matches_unsized_qj6jn() {
        let short = |i: usize| format!("item-{i:05}").into_bytes();
        let long = |i: usize| vec![b'a' + (i % 26) as u8; PACKED_MAX_VALUE + 1];

        // Mirrors the RPUSH command path in `Store`: push the batch, then account for it at
        // command granularity, which is what can flip `forced_quicklist` and stamp the prefix.
        fn rpush_command(l: &mut ListValue, values: &[Vec<u8>], fill: i64) {
            let lp_pre = l.listpack_byte_len();
            let mut raw_add = 0u64;
            for v in values {
                raw_add += v.len() as u64;
                l.push_back(v.clone());
            }
            l.note_rpush_command_grow(lp_pre, raw_add, values.len(), fill);
        }

        fn prefix_len(l: &ListValue) -> usize {
            match l.full_ref().map(|f| f.repr()) {
                Some(ListRepr::Deque(d)) => d.rpush_conversion_prefix_len,
                _ => 0,
            }
        }

        // The grow batch must actually TRIP the conversion at the fill under test, and the
        // limit differs per fill (`list_neg_fill_size`: 4K/8K/16K/32K/64K for -1..-5, a COUNT
        // budget for non-negative fill). A fixed batch silently under-shoots the larger
        // budgets, which is what the vacuity assertion below caught on the first run — the
        // -2 case was proving nothing. Size it from the fill instead.
        fn converting_batch(fill: i64, seed_n: usize) -> Vec<Vec<u8>> {
            const WIDE: usize = 100; // > PACKED_MAX_VALUE, so the repr is Deque by element 1
            let by_bytes = if fill < 0 {
                super::list_neg_fill_size(fill) as usize / WIDE + 2
            } else {
                0
            };
            // Also push the total past PACKED_MAX_ENTRIES so the repr is a Deque and past the
            // count budget for non-negative fill; otherwise no prefix is ever stamped.
            let by_count = (PACKED_MAX_ENTRIES + 2)
                .max(fill.max(0) as usize + 2)
                .saturating_sub(seed_n);
            (0..by_bytes.max(by_count).max(1))
                .map(|i| vec![b'a' + (i % 26) as u8; WIDE])
                .collect()
        }

        const SEED_N: usize = 16;
        let seed: Vec<Vec<u8>> = (0..SEED_N).map(short).collect();
        let fronts: Vec<(String, Vec<Vec<u8>>)> = vec![
            ("1 short head".into(), vec![short(900)]),
            ("2 short heads".into(), (900..902).map(short).collect()),
            // More heads than PACKED_MAX_ENTRIES, so head chunks are created AND filled.
            ("129 short heads".into(), (900..1029).map(short).collect()),
            // Each head alone exceeds PACKED_MAX_VALUE, so the head chunk refuses the append
            // and the direct `ListChunk::Owned` construction is the path taken.
            ("8 long heads".into(), (0..8).map(long).collect()),
        ];

        for (label, front) in &fronts {
            for fill in [-2i64, -1, -3, -5, 128, 32] {
                let grow = converting_batch(fill, SEED_N);
                let (seed, grow) = (&seed, &grow);
                let build = |reference: bool| {
                    let mut l = ListValue::default();
                    rpush_command(&mut l, seed, fill);
                    rpush_command(&mut l, grow, fill);
                    let converted = prefix_len(&l);
                    for v in front {
                        if reference {
                            l.push_front_reference_qj6jn(v.clone());
                        } else {
                            l.push_front(v.clone());
                        }
                    }
                    (l, converted)
                };
                let (want, want_pre) = build(true);
                let (got, got_pre) = build(false);

                // The case must actually exercise the hazard, or it proves nothing.
                assert_ne!(
                    want_pre, 0,
                    "{label} fill {fill}: case never forced an RPUSH conversion"
                );
                assert_eq!(
                    want_pre, got_pre,
                    "{label} fill {fill}: prefix diverged pre-front"
                );
                assert_eq!(
                    prefix_len(&want),
                    prefix_len(&got),
                    "{label} fill {fill}: rpush_conversion_prefix_len diverged after push_front"
                );
                // ABSOLUTE, not just arm-vs-arm: a head insert MUST retire the conversion
                // prefix claim outright. Comparing the two arms to each other would pass if
                // both stopped clearing it; this pins the value the incumbent's node layout
                // depends on, so dropping the `rpush_conversion_prefix_len = 0` line from the
                // sized twin fails here even though every element still round-trips.
                assert_eq!(
                    prefix_len(&got),
                    0,
                    "{label} fill {fill}: head insert left a stale conversion prefix"
                );
                assert_eq!(
                    want.len(),
                    got.len(),
                    "{label} fill {fill}: length diverged"
                );
                assert_eq!(
                    want.listpack_byte_len(),
                    got.listpack_byte_len(),
                    "{label} fill {fill}: lp_bytes diverged"
                );
                assert_eq!(
                    want.iter().map(<[u8]>::to_vec).collect::<Vec<_>>(),
                    got.iter().map(<[u8]>::to_vec).collect::<Vec<_>>(),
                    "{label} fill {fill}: element sequence diverged"
                );
                // THE ONE THAT MATTERS: identical quicklist node boundaries, hence identical
                // DUMP payload against the incumbent.
                assert_eq!(
                    want.quicklist_packed_node_blobs(fill),
                    got.quicklist_packed_node_blobs(fill),
                    "{label} fill {fill}: quicklist NODE BLOBS diverged"
                );
            }
        }
    }

    #[test]
    fn list_bulk_back_matches_incremental_push_qj6jn() {
        fn incremental(values: &[Vec<u8>]) -> (ListValue, u64) {
            let mut l = ListValue::default();
            let mut raw = 0u64;
            for v in values {
                raw += v.len() as u64;
                l.push_back(v.clone());
            }
            (l, raw)
        }

        let short = |i: usize| format!("item-{i:05}").into_bytes();
        let long = |i: usize| vec![b'a' + (i % 26) as u8; PACKED_MAX_VALUE + 1];

        let mut cases: Vec<(String, Vec<Vec<u8>>)> = Vec::new();
        for n in [0usize, 1, 2, 63, 127, 128, 129, 130, 200, 400] {
            cases.push((format!("{n} short"), (0..n).map(short).collect::<Vec<_>>()));
        }
        // An over-long element forces promotion BEFORE the count threshold.
        for at in [0usize, 1, 5, 127, 128, 129] {
            let mut v: Vec<Vec<u8>> = (0..200).map(short).collect();
            if at < v.len() {
                v[at] = long(at);
            }
            cases.push((format!("200 short, long at {at}"), v));
        }
        // Every element over-long: promotes at index 0.
        cases.push(("40 all long".into(), (0..40).map(long).collect()));
        // Exactly at the value boundary must NOT promote on value.
        cases.push((
            "200 elements each exactly PACKED_MAX_VALUE".into(),
            (0..200).map(|_| vec![b'z'; PACKED_MAX_VALUE]).collect(),
        ));

        for (label, values) in &cases {
            let (want, want_raw) = incremental(values);
            let (got, got_raw) = ListValue::bulk_from_back(values.clone(), -2);

            assert_eq!(want_raw, got_raw, "{label}: raw byte total diverged");
            assert_eq!(want.len(), got.len(), "{label}: length diverged");
            assert_eq!(
                want.listpack_byte_len(),
                got.listpack_byte_len(),
                "{label}: lp_bytes diverged"
            );
            assert_eq!(
                want.iter().map(<[u8]>::to_vec).collect::<Vec<_>>(),
                got.iter().map(<[u8]>::to_vec).collect::<Vec<_>>(),
                "{label}: element sequence diverged"
            );
            // THE ONE THAT MATTERS: identical quicklist NODE boundaries, hence identical
            // DUMP payload, at every fill the store can be configured with.
            for fill in [-2i64, -1, -3, -5, 128, 32] {
                assert_eq!(
                    want.quicklist_packed_node_blobs(fill),
                    got.quicklist_packed_node_blobs(fill),
                    "{label}: quicklist node blobs diverged at fill={fill}"
                );
            }
        }

        // THE TEST MUST BE ABLE TO FAIL. The obvious "simplification" of
        // `bulk_from_back` is to hand the batch to `impl From<VecDeque<Vec<u8>>> for
        // ListValue`, which already encodes the same promote predicate. It chunks all N
        // uniformly by LIST_CHUNK_TARGET, while the incremental path lets the first chunk
        // keep growing under the `fill` budget — so it produces DIFFERENT node boundaries
        // and would change DUMP bytes. Asserting that divergence here does two things: it
        // proves the node-blob comparison above is discriminating rather than vacuous, and
        // it stops anyone replacing this builder with the shorter-looking one.
        let straddling: Vec<Vec<u8>> = (0..200).map(short).collect();
        let naive = ListValue::from(straddling.iter().cloned().collect::<VecDeque<Vec<u8>>>());
        let (correct, _) = ListValue::bulk_from_back(straddling.clone(), -2);
        assert_eq!(
            naive.iter().map(<[u8]>::to_vec).collect::<Vec<_>>(),
            correct.iter().map(<[u8]>::to_vec).collect::<Vec<_>>(),
            "the naive builder still holds the same ELEMENTS -- which is why an \
             element-only check would not catch it"
        );
        assert_ne!(
            naive.quicklist_packed_node_blobs(-2),
            correct.quicklist_packed_node_blobs(-2),
            "ListValue::from was expected to chunk DIFFERENTLY from the incremental path; \
             if this now matches, the node-blob assertions above have stopped discriminating \
             and this test needs a new adversary"
        );
    }

    /// (frankenredis-qj6jn) PIN the two independent implementations of the listpack entry
    /// size rule together.
    ///
    /// `fr_store::list_lp_entry_bytes` and `fr_persist::listpack_entry_encoded_len` encode the
    /// SAME upstream layout in two crates. Two shipped levers add the fr-store result straight
    /// into a chunk's `lp_bytes`, which decides node boundaries and therefore DUMP bytes, and
    /// in release nothing checks it. Until now the only thing keeping them in step was a
    /// comment, so a parity fix applied to one copy would silently change bytes on the wire.
    ///
    /// The corpus is every boundary the two implementations branch on, written as literals
    /// rather than generated, so it cannot inherit a bug from either side.
    #[test]
    fn list_lp_entry_bytes_matches_fr_persist_twin_qj6jn() {
        let mut cases: Vec<Vec<u8>> = Vec::new();
        for n in [
            "0",
            "1",
            "127",
            "128",
            "-1",
            "-4096",
            "-4097",
            "4095",
            "4096",
            "32767",
            "-32768",
            "32768",
            "8388607",
            "-8388608",
            "8388608",
            "2147483647",
            "-2147483648",
            "2147483648",
            "9223372036854775807",
            "-9223372036854775808",
        ] {
            cases.push(n.as_bytes().to_vec());
        }
        for t in [
            "007",
            "-0",
            "+1",
            "1.0",
            "",
            " 1",
            "1 ",
            "0x10",
            "9223372036854775808",
        ] {
            cases.push(t.as_bytes().to_vec());
        }
        for len in [0usize, 1, 63, 64, 65, 4095, 4096, 4097] {
            cases.push(vec![b'q'; len]);
        }
        for len in [126usize, 127, 128, 16_380, 16_384] {
            cases.push(vec![b'z'; len]);
        }

        for case in &cases {
            let ours = super::list_lp_entry_bytes(case);
            let theirs = fr_persist::listpack_entry_encoded_len(case) as u64;
            assert_eq!(
                ours,
                theirs,
                "fr-store and fr-persist disagree on the listpack length of {:?} (len {}): \
                 a divergence here moves quicklist node boundaries and so changes DUMP bytes \
                 against the incumbent",
                String::from_utf8_lossy(&case[..case.len().min(24)]),
                case.len()
            );
        }
    }

    #[test]
    fn packed_zset_borrowed_sorted_builder_matches_sorting_builder_i41sx() {
        let ordered = vec![(b"alpha".as_slice(), -1.0), (b"beta", 0.0), (b"gamma", 0.0)];
        assert!(PackedZSet::borrowed_pairs_are_sorted(&ordered));
        let direct = PackedZSet::from_sorted_unique_pairs_borrowed(ordered.clone());
        let sorted = PackedZSet::from_unique_pairs_borrowed(ordered);
        assert_eq!(
            direct.iter().collect::<Vec<_>>(),
            sorted.iter().collect::<Vec<_>>()
        );

        let unordered = vec![(b"gamma".as_slice(), 0.0), (b"alpha", -1.0), (b"beta", 0.0)];
        assert!(!PackedZSet::borrowed_pairs_are_sorted(&unordered));
        let normalized = PackedZSet::from_unique_pairs_borrowed(unordered);
        assert_eq!(
            normalized.iter().collect::<Vec<_>>(),
            vec![(&b"alpha"[..], -1.0), (b"beta", 0.0), (b"gamma", 0.0)]
        );
    }

    #[test]
    fn packed_zset_score_range_early_break_matches_total_order_reference() {
        let negative_nan = f64::from_bits(0xfff8_0000_0000_0001);
        let positive_nan = f64::from_bits(0x7ff8_0000_0000_0001);
        let zset = PackedZSet::from_unique_pairs(vec![
            (b"negative-nan".to_vec(), negative_nan),
            (b"negative-infinity".to_vec(), f64::NEG_INFINITY),
            (b"negative-zero".to_vec(), -0.0),
            (b"positive-zero".to_vec(), 0.0),
            (b"hi-a".to_vec(), 15.0),
            (b"hi-b".to_vec(), 15.0),
            (b"positive-infinity".to_vec(), f64::INFINITY),
            (b"positive-nan".to_vec(), positive_nan),
        ]);

        for (lo, hi) in [
            (negative_nan, positive_nan),
            (f64::NEG_INFINITY, f64::INFINITY),
            (-0.0, 0.0),
            (15.0, 15.0),
            (f64::INFINITY, f64::INFINITY),
            (1.0, -1.0),
            (negative_nan, negative_nan),
            (positive_nan, positive_nan),
        ] {
            let mut candidate = Vec::new();
            zset.for_each_in_score_range(lo, hi, |member, score| {
                candidate.push((member.to_vec(), score.to_bits()));
            });
            let mut reference = Vec::new();
            zset.for_each_in_score_range_impl::<false>(lo, hi, |member, score| {
                reference.push((member.to_vec(), score.to_bits()));
            });
            assert_eq!(candidate, reference, "range [{lo:?}, {hi:?}] diverged");
        }
    }

    #[test]
    fn packed_zset_pop_max_member_only_matches_score_decoding_reference() {
        let pairs: Vec<(Vec<u8>, f64)> = (0_i32..120)
            .map(|index| {
                (
                    format!("member:{index:04}").into_bytes(),
                    f64::from((index % 17) - 8) + f64::from(index % 3) * 0.25,
                )
            })
            .collect();
        let mut candidate = PackedZSet::from_unique_pairs(pairs.clone());
        let mut reference = PackedZSet::from_unique_pairs(pairs);
        loop {
            let candidate_result = candidate.pop_max();
            let reference_result = reference.pop_max_impl::<false>();
            assert_eq!(candidate_result, reference_result);
            assert_eq!(candidate.len(), reference.len());
            assert_eq!(
                candidate.iter().collect::<Vec<_>>(),
                reference.iter().collect::<Vec<_>>()
            );
            if candidate_result.is_none() {
                break;
            }
        }
    }

    proptest! {
        /// PackedZSet must keep `(score, member)` sorted order and match ZADD/
        /// ZREM/ZSCORE/ZRANK against a reference unique-member set sorted by the
        /// SAME comparator (ScoreMember's order). The isomorphism the SortedSet
        /// wiring relies on.
        #[test]
        fn zset_equivalent_to_sorted_reference(ops in proptest::collection::vec(
            (0u8..3, proptest::collection::vec(0u8..3, 0..3), -3i8..4), 0..300)) {
            let mut packed = PackedZSet::new();
            let mut oracle: Vec<(Vec<u8>, f64)> = Vec::new();
            for (op, member, raw_score) in ops {
                let score = f64::from(raw_score);
                match op {
                    0 => {
                        let was_new = !oracle.iter().any(|(m, _)| m == &member);
                        if let Some(e) = oracle.iter_mut().find(|(m, _)| m == &member) {
                            e.1 = score;
                        } else {
                            oracle.push((member.clone(), score));
                        }
                        prop_assert_eq!(packed.insert(&member, score), was_new);
                    }
                    1 => {
                        let existed = oracle.iter().any(|(m, _)| m == &member);
                        oracle.retain(|(m, _)| m != &member);
                        prop_assert_eq!(packed.remove(&member), existed);
                    }
                    _ => {
                        let os = oracle.iter().find(|(m, _)| m == &member).map(|(_, s)| *s);
                        prop_assert_eq!(packed.get_score(&member), os);
                    }
                }
                prop_assert_eq!(packed.len(), oracle.len());
                let mut sorted = oracle.clone();
                sorted.sort_by(|a, b| zset_cmp(a.1, &a.0, b.1, &b.0));
                let got: Vec<(Vec<u8>, f64)> =
                    packed.iter().map(|(m, s)| (m.to_vec(), s)).collect();
                prop_assert_eq!(&got, &sorted);
                // rank == index in the sorted reference
                for (i, (m, _)) in sorted.iter().enumerate() {
                    prop_assert_eq!(packed.rank(m), Some(i));
                    prop_assert_eq!(packed.rank(m), packed.rank_impl::<false>(m));
                    prop_assert_eq!(
                        packed.rank_with_score(m),
                        packed.rank_with_score_impl::<false>(m)
                    );
                }
                prop_assert_eq!(packed.rank(b"missing"), packed.rank_impl::<false>(b"missing"));
                prop_assert_eq!(
                    packed.rank_with_score(b"missing"),
                    packed.rank_with_score_impl::<false>(b"missing")
                );
                // iter_desc == reversed sorted
                let desc: Vec<(Vec<u8>, f64)> =
                    packed.iter_desc().map(|(m, s)| (m.to_vec(), s)).collect();
                let mut sorted_rev = sorted.clone();
                sorted_rev.reverse();
                prop_assert_eq!(&desc, &sorted_rev);
                // index_slice_asc / _desc == sorted/reversed skip+take
                for (start, count) in [(0usize, 2usize), (1, 3), (0, 100), (5, 1)] {
                    let asc_want: Vec<(Vec<u8>, f64)> =
                        sorted.iter().skip(start).take(count).cloned().collect();
                    prop_assert_eq!(packed.index_slice_asc(start, count), asc_want);
                    prop_assert_eq!(
                        packed.index_slice_asc(start, count),
                        packed.index_slice_asc_impl::<false>(start, count)
                    );
                    let desc_want: Vec<(Vec<u8>, f64)> =
                        sorted_rev.iter().skip(start).take(count).cloned().collect();
                    prop_assert_eq!(packed.index_slice_desc(start, count), desc_want);
                    prop_assert_eq!(
                        packed.index_slice_desc(start, count),
                        packed.index_slice_desc_impl::<false>(start, count)
                    );
                }
                // for_each_in_score_range == sorted filtered to [lo, hi]
                for (lo, hi) in [
                    (f64::NEG_INFINITY, f64::INFINITY),
                    (-2.0, 2.0),
                    (-0.0, 0.0),
                    (1.0, 3.0),
                    (3.0, 1.0),
                ] {
                    let mut got_range: Vec<(Vec<u8>, f64)> = Vec::new();
                    packed.for_each_in_score_range(lo, hi, |m, s| got_range.push((m.to_vec(), s)));
                    let mut old_range: Vec<(Vec<u8>, f64)> = Vec::new();
                    packed.for_each_in_score_range_impl::<false>(lo, hi, |m, s| {
                        old_range.push((m.to_vec(), s));
                    });
                    let want_range: Vec<(Vec<u8>, f64)> = sorted
                        .iter()
                        .filter(|(_, s)| *s >= lo && *s <= hi)
                        .cloned()
                        .collect();
                    prop_assert_eq!(&got_range, &old_range);
                    prop_assert_eq!(&got_range, &want_range);
                }
            }
        }

        /// pop_min/pop_max drain the ends in sorted order (ZPOPMIN/ZPOPMAX).
        #[test]
        fn zset_pop_min_max(members in proptest::collection::vec(
            (proptest::collection::vec(0u8..4, 1..3), -3i8..4), 0..20)) {
            let mut packed = PackedZSet::new();
            let mut oracle: Vec<(Vec<u8>, f64)> = Vec::new();
            for (m, raw) in members {
                let s = f64::from(raw);
                if let Some(e) = oracle.iter_mut().find(|(om, _)| om == &m) {
                    e.1 = s;
                } else {
                    oracle.push((m.clone(), s));
                }
                packed.insert(&m, s);
            }
            oracle.sort_by(|a, b| zset_cmp(a.1, &a.0, b.1, &b.0));
            // pop from both ends, alternating, comparing to the reference deque.
            let mut deque: std::collections::VecDeque<(Vec<u8>, f64)> = oracle.into();
            let mut take_min = true;
            while !deque.is_empty() {
                if take_min {
                    prop_assert_eq!(packed.pop_min(), deque.pop_front());
                } else {
                    prop_assert_eq!(packed.pop_max(), deque.pop_back());
                }
                take_min = !take_min;
            }
            prop_assert_eq!(packed.pop_min(), None);
            prop_assert_eq!(packed.pop_max(), None);
            prop_assert_eq!(packed.len(), 0);
        }
    }

    #[test]
    fn packed_zset_desc_slice_matches_full_materialization_reference() {
        let negative_nan = f64::from_bits(0xfff8_0000_0000_0001);
        let positive_nan = f64::from_bits(0x7ff8_0000_0000_0001);
        let zset = PackedZSet::from_unique_pairs(vec![
            (b"negative-nan".to_vec(), negative_nan),
            (b"negative-infinity".to_vec(), f64::NEG_INFINITY),
            (b"negative-zero".to_vec(), -0.0),
            (b"positive-zero".to_vec(), 0.0),
            (b"tie-a".to_vec(), 15.0),
            (b"tie-b".to_vec(), 15.0),
            (b"positive-infinity".to_vec(), f64::INFINITY),
            (b"positive-nan".to_vec(), positive_nan),
        ]);

        for (start, count) in [
            (0, 0),
            (0, 1),
            (0, usize::MAX),
            (1, 3),
            (zset.len() - 1, 2),
            (zset.len(), 1),
            (zset.len() + 1, 1),
            (usize::MAX, usize::MAX),
        ] {
            let candidate: Vec<_> = zset
                .index_slice_desc(start, count)
                .into_iter()
                .map(|(member, score)| (member, score.to_bits()))
                .collect();
            let reference: Vec<_> = zset
                .index_slice_desc_impl::<false>(start, count)
                .into_iter()
                .map(|(member, score)| (member, score.to_bits()))
                .collect();
            assert_eq!(candidate, reference, "slice ({start}, {count}) diverged");
        }
    }

    #[test]
    fn packed_zset_asc_slice_skips_scores_bit_identically() {
        let negative_nan = f64::from_bits(0xfff8_0000_0000_0001);
        let positive_nan = f64::from_bits(0x7ff8_0000_0000_0001);
        let zset = PackedZSet::from_unique_pairs(vec![
            (b"negative-nan".to_vec(), negative_nan),
            (b"negative-infinity".to_vec(), f64::NEG_INFINITY),
            (b"negative-zero".to_vec(), -0.0),
            (b"positive-zero".to_vec(), 0.0),
            (b"tie-a".to_vec(), 15.0),
            (b"tie-b".to_vec(), 15.0),
            (b"positive-infinity".to_vec(), f64::INFINITY),
            (b"positive-nan".to_vec(), positive_nan),
        ]);

        for (start, count) in [
            (0, 0),
            (0, 1),
            (0, usize::MAX),
            (1, 3),
            (zset.len() - 1, 2),
            (zset.len(), 1),
            (zset.len() + 1, 1),
            (usize::MAX, usize::MAX),
        ] {
            let candidate: Vec<_> = zset
                .index_slice_asc(start, count)
                .into_iter()
                .map(|(member, score)| (member, score.to_bits()))
                .collect();
            let reference: Vec<_> = zset
                .index_slice_asc_impl::<false>(start, count)
                .into_iter()
                .map(|(member, score)| (member, score.to_bits()))
                .collect();
            assert_eq!(candidate, reference, "slice ({start}, {count}) diverged");
        }
    }

    #[test]
    fn packed_zset_borrowed_asc_slice_skips_scores_bit_identically() {
        let negative_nan = f64::from_bits(0xfff8_0000_0000_0001);
        let positive_nan = f64::from_bits(0x7ff8_0000_0000_0001);
        let zset = PackedZSet::from_unique_pairs(vec![
            (b"negative-nan".to_vec(), negative_nan),
            (b"negative-infinity".to_vec(), f64::NEG_INFINITY),
            (b"negative-zero".to_vec(), -0.0),
            (b"positive-zero".to_vec(), 0.0),
            (b"tie-a".to_vec(), 15.0),
            (b"tie-b".to_vec(), 15.0),
            (b"positive-infinity".to_vec(), f64::INFINITY),
            (b"positive-nan".to_vec(), positive_nan),
        ]);

        for (start, count) in [
            (0, 0),
            (0, 1),
            (0, usize::MAX),
            (1, 3),
            (zset.len() - 1, 2),
            (zset.len(), 1),
            (zset.len() + 1, 1),
            (usize::MAX, usize::MAX),
        ] {
            let mut candidate = Vec::new();
            zset.for_each_index_slice_asc(start, count, |member, score| {
                candidate.push((member.to_vec(), score.to_bits()));
            });
            let mut reference = Vec::new();
            zset.for_each_index_slice_asc_impl::<false>(start, count, |member, score| {
                reference.push((member.to_vec(), score.to_bits()));
            });
            assert_eq!(candidate, reference, "slice ({start}, {count}) diverged");
        }
    }

    #[test]
    fn packed_zset_borrowed_desc_slice_windows_bit_identically() {
        let negative_nan = f64::from_bits(0xfff8_0000_0000_0001);
        let positive_nan = f64::from_bits(0x7ff8_0000_0000_0001);
        let zset = PackedZSet::from_unique_pairs(vec![
            (b"negative-nan".to_vec(), negative_nan),
            (b"negative-infinity".to_vec(), f64::NEG_INFINITY),
            (b"negative-zero".to_vec(), -0.0),
            (b"positive-zero".to_vec(), 0.0),
            (b"tie-a".to_vec(), 15.0),
            (b"tie-b".to_vec(), 15.0),
            (b"positive-infinity".to_vec(), f64::INFINITY),
            (b"positive-nan".to_vec(), positive_nan),
        ]);

        for (start, count) in [
            (0, 0),
            (0, 1),
            (0, usize::MAX),
            (1, 3),
            (zset.len() - 1, 2),
            (zset.len(), 1),
            (zset.len() + 1, 1),
            (usize::MAX, usize::MAX),
        ] {
            let mut candidate = Vec::new();
            zset.for_each_index_slice_desc(start, count, |member, score| {
                candidate.push((member.to_vec(), score.to_bits()));
            });
            let mut reference = Vec::new();
            zset.for_each_index_slice_desc_impl::<false>(start, count, |member, score| {
                reference.push((member.to_vec(), score.to_bits()));
            });
            assert_eq!(candidate, reference, "slice ({start}, {count}) diverged");
        }
    }

    #[test]
    fn map_insert_update_keeps_position() {
        let mut m = PackedStrMap::new();
        assert_eq!(m.insert(b"a".to_vec(), b"1".to_vec()), None);
        assert_eq!(m.insert(b"b".to_vec(), b"2".to_vec()), None);
        assert_eq!(m.insert(b"c".to_vec(), b"3".to_vec()), None);
        // updating an existing field keeps its position, returns the old value,
        // and handles a value-length change (1 -> 5 bytes).
        assert_eq!(
            m.insert(b"b".to_vec(), b"22222".to_vec()),
            Some(b"2".to_vec())
        );
        let pairs: Vec<(&[u8], &[u8])> = m.iter().collect();
        assert_eq!(
            pairs,
            vec![(&b"a"[..], &b"1"[..]), (b"b", b"22222"), (b"c", b"3")]
        );
        assert_eq!(m.get(b"b"), Some(&b"22222"[..]));
        assert_eq!(m.shift_remove(b"a"), Some(b"1".to_vec()));
        assert_eq!(m.get_index(0), Some((&b"b"[..], &b"22222"[..])));
        assert_eq!(m.len(), 2);
    }

    // (frankenredis-vizeb) ChunkedList::locate now walks from the nearer end.
    // It MUST return exactly the same (chunk_idx, local_idx) as a front-only walk
    // for every index, and ListValue::get must return the right element from both
    // halves. A/B: deep-tail locate goes O(num_chunks) -> O(1).
    #[test]
    fn chunked_list_locate_nearer_end_isomorphic_and_faster_listidx() {
        // Front-only reference == the pre-listidx implementation.
        fn front_only_locate(cl: &ChunkedList, idx: usize) -> Option<(usize, usize)> {
            if idx >= cl.len {
                return None;
            }
            let mut base = 0usize;
            for (chunk_idx, chunk) in cl.chunks.iter().enumerate() {
                let next = base + chunk.len();
                if idx < next {
                    return Some((chunk_idx, idx - base));
                }
                base = next;
            }
            None
        }

        // Several lengths straddling chunk boundaries (LIST_CHUNK_TARGET=128).
        for &n in &[1usize, 127, 128, 129, 1000, 4096] {
            let d: VecDeque<Vec<u8>> = (0..n).map(|i| format!("e{i}").into_bytes()).collect();
            let cl = ChunkedList::from(d);
            assert_eq!(cl.len(), n);
            for idx in 0..n {
                assert_eq!(
                    cl.locate(idx),
                    front_only_locate(&cl, idx),
                    "n={n} idx={idx}: nearer-end locate diverged from front-only"
                );
                // And the located element is the right one.
                assert_eq!(cl.get(idx), Some(format!("e{idx}").into_bytes().as_slice()));
            }
            assert_eq!(cl.locate(n), None);
        }

        // A/B: deep-tail locate. Old front-walk is O(num_chunks); new is O(1).
        let n = 400_000usize;
        let d: VecDeque<Vec<u8>> = (0..n).map(|i| format!("e{i}").into_bytes()).collect();
        let cl = ChunkedList::from(d);
        let tail = n - 1;
        let reps = 200_000usize;

        let mut acc = 0usize;
        let t0 = std::time::Instant::now();
        for _ in 0..reps {
            acc += front_only_locate(std::hint::black_box(&cl), std::hint::black_box(tail))
                .map_or(0, |(c, _)| c);
        }
        let old_ns = t0.elapsed().as_nanos().max(1);
        std::hint::black_box(acc);

        let mut acc2 = 0usize;
        let t1 = std::time::Instant::now();
        for _ in 0..reps {
            acc2 += cl.locate(std::hint::black_box(tail)).map_or(0, |(c, _)| c);
        }
        let new_ns = t1.elapsed().as_nanos().max(1);
        std::hint::black_box(acc2);

        let chunks = n.div_ceil(LIST_CHUNK_TARGET);
        println!(
            "ChunkedList tail-locate A/B (n={n}, {chunks} chunks, x{reps}): front-walk={old_ns}ns nearer-end={new_ns}ns ratio={:.1}x",
            old_ns as f64 / new_ns as f64
        );
        assert!(
            (old_ns as f64 / new_ns as f64) > 2.0 || cfg!(debug_assertions),
            "expected >2x, got {:.1}x",
            old_ns as f64 / new_ns as f64
        );
    }

    // (frankenredis-c92f6) `from_restored_quicklist2_nodes` now folds the
    // growth-state totals during construction instead of calling
    // `rebuild_growth_state`, which re-walked every restored element. Pin the
    // equivalence: building the value and THEN running the old fold must not
    // change `lp_bytes` / `forced_quicklist` (nor `len`), for every node shape.
    //
    // The non-canonical case is the load-bearing one: a listpack whose entries
    // are STRING-encoded even though their bytes parse as integers. Deriving
    // `enc_total` from the listpack header's `total_bytes` would report the
    // on-wire size and silently change OBJECT ENCODING; summing
    // `list_lp_entry_bytes` per element (as both the fold and the fused pass do)
    // reports the canonical re-encoded size. These must stay equal.
    fn string_encoded_listpack(entries: &[&[u8]]) -> Vec<u8> {
        let mut encoded = Vec::new();
        for entry in entries {
            let start = encoded.len();
            assert!(entry.len() < 64, "test helper only emits 6-bit-len strings");
            encoded.push(0x80 | entry.len() as u8);
            encoded.extend_from_slice(entry);
            let data_len = encoded.len() - start;
            crate::encode_listpack_backlen(&mut encoded, data_len);
        }
        crate::finish_listpack_entries(encoded, entries.len()).expect("listpack fits")
    }

    fn listpack_node(bytes: Vec<u8>) -> super::RestoredListNode {
        let spans = decode_retained_listpack_spans(&bytes).expect("test listpack must decode");
        let (entries, integer_bytes) = spans.into_parts();
        super::RestoredListNode::Listpack {
            bytes,
            entries,
            integer_bytes,
        }
    }

    #[test]
    fn restored_listpack_keeps_compact_spans_and_integer_arena_gvm6z() {
        let values: Vec<&[u8]> = vec![
            b"alpha",
            b"-17",
            b"-9223372036854775808",
            b"9223372036854775807",
            b"omega",
        ];
        let blob = crate::encode_listpack_strings(&values).expect("fixture encodes");
        let original_payload_len = blob.len();
        let value = ListValue::from_restored_quicklist2_nodes(vec![listpack_node(blob)]);

        assert!(
            value.is_deque(),
            "a restored node must retain its listpack representation"
        );
        let Some(ListRepr::Deque(chunks)) = value.full_ref().map(|f| f.repr()) else {
            return;
        };
        assert!(
            matches!(chunks.chunks.front(), Some(ListChunk::Listpack { .. })),
            "the restored node must remain a retained listpack chunk"
        );
        let Some(ListChunk::Listpack {
            bytes,
            entries,
            integer_bytes,
        }) = chunks.chunks.front()
        else {
            return;
        };
        assert_eq!(
            bytes.len(),
            original_payload_len,
            "decimal bytes must not extend payload"
        );
        assert_eq!(
            integer_bytes.as_slice(),
            b"-17-92233720368547758089223372036854775807"
        );
        assert!(
            std::mem::size_of::<RetainedListpackValueSpan>() <= 12,
            "retained span is {} bytes",
            std::mem::size_of::<RetainedListpackValueSpan>()
        );
        let got: Vec<&[u8]> = value.iter().collect();
        assert_eq!(
            got, values,
            "list reads must borrow the retained decimal arena"
        );
        assert_eq!(
            entries.len(),
            values.len(),
            "one compact span per list element"
        );
    }

    fn assert_fused_totals_match_rewalk(
        label: &str,
        make: impl Fn() -> Vec<super::RestoredListNode>,
        expect_len: usize,
    ) {
        let mut fused = ListValue::from_restored_quicklist2_nodes(make());
        let (lp_bytes, forced, decided) = (
            fused.listpack_byte_len(),
            fused.is_forced_quicklist(),
            fused.encoding_decided_by_write(),
        );
        assert_eq!(fused.len(), expect_len, "{label}: element count");

        // Re-run the exact fold the old code performed.
        fused.rebuild_growth_state();
        assert_eq!(
            fused.listpack_byte_len(),
            lp_bytes,
            "{label}: lp_bytes drifted"
        );
        // multi-node payloads pin forced_quicklist AFTER the fold, so compare the
        // fold's own verdict only where the constructor did not override it.
        if !decided {
            assert_eq!(
                fused.is_forced_quicklist(),
                forced,
                "{label}: forced_quicklist drifted"
            );
        }
    }

    /// (frankenredis-qj6jn) PINS LEVER 1's GUARD, which nothing pinned before.
    ///
    /// `2904626f5` claimed the c92f6 fixture above was a ready-made mutation test for the
    /// canonical-i64 guard. It is not, and the reason is worth keeping: that fixture mixes
    /// canonical ints (`123`) with non-canonical ones (`00`, the 23-digit overflow). Whichever way
    /// the guard's condition is written, SOME entry trips it, `derivable` goes false, the chunk
    /// total is computed BY the per-entry walk -- and the `debug_assert_eq!` then compares the walk
    /// against itself. Tautological, in both directions. Flipping `is_some` to `is_none` there
    /// leaves the suite green, which was measured, not assumed.
    ///
    /// The assert only has teeth when `derivable` stays TRUE, so the fixture has to be entries that
    /// the CORRECT guard fires on and the WRONG one does not: all canonical, string-encoded
    /// integers. Under the correct `is_some` the guard fires, the walk is used, and lp_bytes is the
    /// re-encoded total. Under `is_none` the guard never fires, the blob-length derivation is used
    /// instead, and it disagrees -- a string-encoded `123` occupies 5 source bytes and re-encodes
    /// to 2.
    #[test]
    fn restored_guard_fires_on_canonical_ints_stored_as_strings_qj6jn() {
        // Every entry: canonical decimal, stored with the 6-bit STRING encoding. No `00`, no
        // overflow, no letters -- nothing that would trip the guard under the inverted condition.
        let canonical_ints: Vec<&[u8]> = vec![b"123", b"4096", b"-1", b"0", b"32767"];
        let lp = string_encoded_listpack(&canonical_ints);
        let expected: u64 = {
            let entries = fr_persist::listpack::decode_value_spans(&lp).expect("fixture decodes");
            super::LIST_LP_OVERHEAD
                + entries
                    .iter()
                    .map(|span| super::list_lp_entry_bytes(span.as_bytes(&lp)))
                    .sum::<u64>()
        };
        let value = ListValue::from_restored_quicklist2_nodes(vec![listpack_node(lp)]);
        assert_eq!(
            value.listpack_byte_len(),
            expected,
            "the guard must surrender the derivation for canonical ints stored as strings, so \
             lp_bytes is the RE-ENCODED walk total, not the source blob length"
        );
    }

    // Never had its #[test] attribute: clippy's dead-code pass (2026-09-03) was the first
    // thing to notice it had not run since 76b07f291.
    #[test]
    fn restored_quicklist2_fused_growth_totals_match_rebuild_walk_c92f6() {
        // canonical: mixed strings + integer-encoded entries
        let canonical: Vec<&[u8]> = vec![b"member:0001", b"42", b"-9999", b"x"];
        let canonical_lp = crate::encode_listpack_strings(&canonical).expect("lp");
        assert_fused_totals_match_rewalk(
            "canonical single node",
            || vec![listpack_node(canonical_lp.clone())],
            canonical.len(),
        );

        // NON-CANONICAL: int-looking values stored as listpack STRINGS.
        // (frankenredis-qj6jn) `99999999999999999999999` is the case that distinguishes the two
        // candidate guard conditions: it is a CANONICAL decimal that OVERFLOWS i64, so
        // `list_lp_int` rejects it, fr re-encodes it as a string, and the derivation is CORRECT --
        // the guard must NOT fire. A form-only canonicality test would have fired and surrendered
        // the chunk for nothing.
        let noncanon: Vec<&[u8]> = vec![
            b"123",
            b"4096",
            b"-1",
            b"0",
            b"00",
            b"9223372036854775807",
            b"99999999999999999999999",
        ];
        let noncanon_lp = string_encoded_listpack(&noncanon);
        assert_fused_totals_match_rewalk(
            "non-canonical string-encoded ints",
            || vec![listpack_node(noncanon_lp.clone())],
            noncanon.len(),
        );

        // plain nodes only (large elements)
        assert_fused_totals_match_rewalk(
            "plain nodes",
            || {
                vec![
                    super::RestoredListNode::Plain(vec![b'a'; 100]),
                    super::RestoredListNode::Plain(b"77".to_vec()),
                ]
            },
            2,
        );

        // mixed multi-node: plain + listpack interleaved (also exercises the
        // plain-chunk flush between listpack nodes)
        assert_fused_totals_match_rewalk(
            "mixed multi-node",
            || {
                vec![
                    super::RestoredListNode::Plain(vec![b'z'; 70]),
                    listpack_node(canonical_lp.clone()),
                    super::RestoredListNode::Plain(b"5".to_vec()),
                    listpack_node(noncanon_lp.clone()),
                ]
            },
            2 + canonical.len() + noncanon.len(),
        );

        // budget boundary: enough raw bytes to trip forced_quicklist
        assert_fused_totals_match_rewalk(
            "over LIST_DEFAULT_BUDGET",
            || {
                (0..200)
                    .map(|i| super::RestoredListNode::Plain(vec![b'q'; 50 + (i % 3)]))
                    .collect()
            },
            200,
        );
    }

    #[test]
    fn pop_front_n_matches_pop_front_loop_cc() {
        // (cc_fr) ListValue::pop_front_n(count) MUST be byte-identical (returned values in pop
        // order, residual contents, len, lp_bytes) to calling pop_front() count times — across the
        // Packed repr (the O(n)-drain fast path) and the Deque repr (>128 elems, per-pop loop), for
        // count < / == / > len, incl. emptying the list.
        for &(total, popn) in &[
            (0usize, 3usize),
            (1, 1),
            (5, 3),
            (10, 10),
            (10, 25),
            (128, 64),
            (128, 128),
            (200, 50),
            (200, 200),
        ] {
            let build = || {
                let mut l = ListValue::default();
                for i in 0..total {
                    l.push_back(format!("elem:{i:05}").into_bytes());
                }
                l
            };
            let mut a = build();
            let mut b = build();
            let mut want = Vec::new();
            for _ in 0..popn {
                match b.pop_front() {
                    Some(v) => want.push(v),
                    None => break,
                }
            }
            let got = a.pop_front_n(popn);
            assert_eq!(got, want, "returned @ total={total} popn={popn}");
            assert_eq!(a.len(), b.len(), "len @ total={total} popn={popn}");
            assert_eq!(
                a.iter().map(<[u8]>::to_vec).collect::<Vec<_>>(),
                b.iter().map(<[u8]>::to_vec).collect::<Vec<_>>(),
                "residual @ total={total} popn={popn}"
            );
            assert_eq!(
                a.listpack_byte_len(),
                b.listpack_byte_len(),
                "lp_bytes @ total={total} popn={popn}"
            );
        }
    }

    #[test]
    fn pop_back_n_matches_pop_back_loop_cc() {
        // (cc_fr) ListValue::pop_back_n(count) MUST be byte-identical (returned values in pop order
        // = LAST element first, residual, len, lp_bytes) to calling pop_back() count times — across
        // Packed (O(len) scan+truncate) and Deque (per-pop loop), count < / == / > len incl. empty.
        for &(total, popn) in &[
            (0usize, 3usize),
            (1, 1),
            (5, 3),
            (10, 10),
            (10, 25),
            (128, 64),
            (128, 128),
            (200, 50),
            (200, 200),
        ] {
            let build = || {
                let mut l = ListValue::default();
                for i in 0..total {
                    l.push_back(format!("elem:{i:05}").into_bytes());
                }
                l
            };
            let mut a = build();
            let mut b = build();
            let mut want = Vec::new();
            for _ in 0..popn {
                match b.pop_back() {
                    Some(v) => want.push(v),
                    None => break,
                }
            }
            let got = a.pop_back_n(popn);
            assert_eq!(got, want, "returned @ total={total} popn={popn}");
            assert_eq!(a.len(), b.len(), "len @ total={total} popn={popn}");
            assert_eq!(
                a.iter().map(<[u8]>::to_vec).collect::<Vec<_>>(),
                b.iter().map(<[u8]>::to_vec).collect::<Vec<_>>(),
                "residual @ total={total} popn={popn}"
            );
            assert_eq!(
                a.listpack_byte_len(),
                b.listpack_byte_len(),
                "lp_bytes @ total={total} popn={popn}"
            );
        }
    }

    /// (frankenredis-gein3) The SINTER probe path — `GenericSet::contains` down through
    /// `CompactFieldMap::lookup_slot_prehashed` — is the per-member cost of an
    /// intersection, and it now carries `#[inline]` hints. A hint has no semantics, so it
    /// cannot be mutation-tested; what CAN be pinned is that the probe itself answers
    /// exactly as a linear scan does, across BOTH encodings and at the boundary where the
    /// set flips from one to the other.
    ///
    /// The oracle is a linear scan written here, not anything derived from the structure
    /// under test, so a bug in the hash, the tag pre-check, the varint decode or the
    /// probe's wraparound all surface as a disagreement.
    #[test]
    fn generic_set_contains_agrees_with_a_linear_scan_across_both_encodings() {
        use super::GenericSet;

        // Spans the packed->hash promotion boundary so both arms of the enum are covered,
        // including the size where the set has just converted.
        for n in [0usize, 1, 7, 128, 129, 300] {
            let mut set = GenericSet::default();
            let members: Vec<Vec<u8>> = (0..n).map(|i| format!("m{i:04}").into_bytes()).collect();
            for m in &members {
                set.insert(m.clone());
            }

            // Every member present must be found.
            for m in &members {
                assert!(
                    set.contains(m),
                    "n={n}: inserted member {:?} not found",
                    String::from_utf8_lossy(m)
                );
            }

            // Absent probes, including ones chosen to collide on length and prefix with
            // real members, must be rejected.
            for probe in [
                b"".to_vec(),
                b"m".to_vec(),
                b"m0000x".to_vec(),
                format!("m{:04}", n + 1).into_bytes(),
                format!("m{n:04}").into_bytes(),
                b"\xff\xfe".to_vec(),
                vec![0u8; 3],
            ] {
                let want = members.iter().any(|m| m.as_slice() == probe.as_slice());
                assert_eq!(
                    set.contains(&probe),
                    want,
                    "n={n}: disagreed with linear scan on {:?}",
                    String::from_utf8_lossy(&probe)
                );
            }

            // And the exhaustive cross-check: every member against every probe position,
            // which is what a real intersection does.
            for m in &members {
                let want = members.iter().any(|x| x == m);
                assert_eq!(set.contains(m), want, "n={n}: self-probe disagreed");
            }
        }
    }

    /// Removal must leave the probe path correct: a tombstoned slot has to keep later
    /// entries reachable, which is exactly the case `lookup_slot_prehashed`'s
    /// `s != CFM_TOMB` branch exists for and the one an inlining change would expose if
    /// it disturbed control flow.
    #[test]
    fn generic_set_contains_is_correct_across_tombstones() {
        use super::GenericSet;
        let mut set = GenericSet::default();
        let members: Vec<Vec<u8>> = (0..200).map(|i| format!("k{i:04}").into_bytes()).collect();
        for m in &members {
            set.insert(m.clone());
        }
        // Remove every third member, then assert the survivors are all still reachable
        // and the removed ones are all gone.
        let mut removed = Vec::new();
        for (i, m) in members.iter().enumerate() {
            if i % 3 == 0 {
                assert!(set.swap_remove(m), "remove reported absent for {i}");
                removed.push(m.clone());
            }
        }
        for (i, m) in members.iter().enumerate() {
            let want = i % 3 != 0;
            assert_eq!(set.contains(m), want, "after tombstoning, member {i} wrong");
        }
        assert_eq!(removed.len(), 67);
    }

    #[test]
    fn packed_node_totals_from_listpack_matches_orig_33832() {
        let empty_lp = crate::encode_listpack_strings(&[]).expect("empty lp");
        assert_eq!(
            super::packed_node_totals_from_listpack(&empty_lp),
            super::packed_node_totals_from_listpack_orig(&empty_lp),
        );
        assert_eq!(super::packed_node_totals_from_listpack(&empty_lp), Ok(None));

        let mixed_items: Vec<Vec<u8>> = vec![
            b"alpha".to_vec(),
            b"0".to_vec(),
            b"-1".to_vec(),
            b"127".to_vec(),
            b"128".to_vec(),
            b"-4096".to_vec(),
            b"32767".to_vec(),
            b"100000".to_vec(),
            b"2147483647".to_vec(),
            b"9223372036854775807".to_vec(),
            b"-9223372036854775808".to_vec(),
            b"007".to_vec(),
            b"-0".to_vec(),
            b"20260818T000001".to_vec(),
            vec![b'x'; 300],
        ];
        let mixed_refs: Vec<&[u8]> = mixed_items.iter().map(Vec::as_slice).collect();
        let mixed_lp = crate::encode_listpack_strings(&mixed_refs).expect("mixed lp");
        assert_eq!(
            super::packed_node_totals_from_listpack(&mixed_lp),
            super::packed_node_totals_from_listpack_orig(&mixed_lp),
        );

        // Non-derivable listpack: manually craft a 1-element listpack where "42" is
        // string-encoded (0x82 '4' '2', backlen 0x03) instead of integer-encoded.
        let non_derivable_lp: [u8; 11] = [
            11, 0, 0, 0, // total_bytes = 11
            1, 0, // num_elements = 1
            0x82, b'4', b'2', 0x03, // 6-bit string len=2 ("42"), backlen=3
            0xFF, // EOF
        ];
        assert_eq!(
            super::packed_node_totals_from_listpack(&non_derivable_lp),
            super::packed_node_totals_from_listpack_orig(&non_derivable_lp),
        );

        // Malformed listpack
        let bad_lp: [u8; 6] = [6, 0, 0, 0, 0, 0];
        assert_eq!(
            super::packed_node_totals_from_listpack(&bad_lp),
            super::packed_node_totals_from_listpack_orig(&bad_lp),
        );
    }

    #[test]
    fn verbatim_listpack_hash_lazy_slots_and_zero_alloc_materialize_33832() {
        let lp_items: &[&[u8]] = &[b"f1", b"v1", b"f2", b"v2", b"f3", b"v3"];
        let lp = crate::encode_listpack_strings(lp_items).expect("lp");
        assert!(lp.len() < 64);
        let mut rdb_str = Vec::with_capacity(1 + lp.len());
        rdb_str.push(lp.len() as u8);
        rdb_str.extend_from_slice(&lp);

        let vhash = super::VerbatimListpackHash::pending(rdb_str.clone(), 3, 2);
        assert!(vhash.decoded.get().is_none());

        // Sequential iteration decodes spans without building the FNV-1a slot index.
        let collected: Vec<(&[u8], &[u8])> = vhash.iter().collect();
        assert_eq!(
            collected,
            vec![
                (&b"f1"[..], &b"v1"[..]),
                (&b"f2"[..], &b"v2"[..]),
                (&b"f3"[..], &b"v3"[..]),
            ]
        );
        assert!(
            vhash.decoded.get().expect("decoded").slots.get().is_none(),
            "sequential iter() must not allocate or build the slot table"
        );

        // Point lookup lazily populates the slot table and resolves present/absent fields.
        assert_eq!(vhash.get(b"f2"), Some(&b"v2"[..]));
        assert_eq!(vhash.get(b"f1"), Some(&b"v1"[..]));
        assert_eq!(vhash.get(b"f3"), Some(&b"v3"[..]));
        assert_eq!(vhash.get(b"missing"), None);
        assert!(vhash.decoded.get().expect("decoded").slots.get().is_some());

        // Mutation on a pending HashFieldMap::Listpack materializes directly from spans.
        let mut map = super::HashFieldMap::pending_from_rdb_listpack(rdb_str, 3, 2, 512, 64)
            .expect("pending listpack hash");
        assert!(map.insert(b"f4".to_vec(), b"v4".to_vec()).is_none());
        assert_eq!(map.len(), 4);
        assert_eq!(map.get(b"f1"), Some(&b"v1"[..]));
        assert_eq!(map.get(b"f2"), Some(&b"v2"[..]));
        assert_eq!(map.get(b"f3"), Some(&b"v3"[..]));
        assert_eq!(map.get(b"f4"), Some(&b"v4"[..]));
    }

    #[test]
    fn packed_stream_trim_preserves_partial_head_node_for_approx_maxlen() {
        // Mirrors upstream tests/unit/type/stream.tcl "XTRIM with MAXLEN option basic test":
        // 1000 entries -> exact 666 -> exact 555 (partial head node of 55 + five 100-nodes)
        // -> approx 444 removes the 55-node leaving 500 -> approx 400 leaves 400.
        let mut log = super::PackedStreamLog::new();
        for i in 1..=1000u64 {
            log.insert_with_node_max((i, 0), &[(b"xitem".as_slice(), b"v".as_slice())], 100);
        }
        assert_eq!(log.len(), 1000);
        assert_eq!(log.trim_front_exact(334), 334);
        assert_eq!(log.len(), 666);
        assert_eq!(log.trim_front_exact(111), 111);
        assert_eq!(log.len(), 555);
        assert_eq!(log.trim_maxlen_approx(444, Some(10_000)), 55);
        assert_eq!(log.len(), 500);
        assert_eq!(log.trim_maxlen_approx(400, Some(10_000)), 100);
        assert_eq!(log.len(), 400);

        // Mirrors "XADD with LIMIT consecutive calls" with stream-node-max-entries = 10.
        let mut small = super::PackedStreamLog::new();
        for i in 1..=100u64 {
            small.insert_with_node_max((i, 0), &[(b"f".as_slice(), b"v".as_slice())], 10);
        }
        small.insert_with_node_max((101, 0), &[(b"f".as_slice(), b"v".as_slice())], 10);
        assert_eq!(small.trim_maxlen_approx(55, Some(30)), 30);
        assert_eq!(small.len(), 71);
        small.insert_with_node_max((102, 0), &[(b"f".as_slice(), b"v".as_slice())], 10);
        assert_eq!(small.trim_maxlen_approx(55, Some(30)), 10);
        assert_eq!(small.len(), 62);
    }

    #[test]
    fn small_collections_stay_compact_and_zero_slack_on_bulk_create() {
        assert_eq!(std::mem::size_of::<super::HashFieldMap>(), 16);
        assert_eq!(std::mem::size_of::<super::GenericSet>(), 16);
        assert_eq!(std::mem::size_of::<super::ListValue>(), 16);

        // 10-field hash: exact packed buffer allocation with zero over-reservation.
        let owned_pairs: Vec<(Vec<u8>, Vec<u8>)> = (0..10)
            .map(|i| {
                (
                    format!("f{i}").into_bytes(),
                    format!("val{i:04}").into_bytes(),
                )
            })
            .collect();
        let borrowed_pairs: Vec<(&[u8], &[u8])> = owned_pairs
            .iter()
            .map(|(k, v)| (k.as_slice(), v.as_slice()))
            .collect();
        let hmap = super::HashFieldMap::from_unique_pairs_borrowed(&borrowed_pairs);
        assert!(hmap.is_packed(), "expected Packed hash, got {hmap:?}");
        assert_eq!(hmap.len(), 10);
        // 10 * (2 + 7) = 90 payload bytes + 8 B header = 98 B -> PackedSlab<104> (112 B).
        assert_eq!(hmap.allocated_heap_bytes(), 112);

        // 50-member string set: single-allocation fixed-length slab (50x5=250B + 8B -> 320B).
        let members: Vec<Vec<u8>> = (0..50).map(|i| format!("m{i:04}").into_bytes()).collect();
        let gset = super::GenericSet::from_unique_str_members(&members);
        assert!(
            gset.is_packed_storage(),
            "expected Packed set, got {gset:?}"
        );
        assert_eq!(gset.len(), 50);
        assert_eq!(gset.allocated_heap_bytes(), 320);

        // 50-member zset with scores 0..49: exact 1-byte compact score encoding (350 B vs 700 B raw f64).
        let zpairs: Vec<(&[u8], f64)> = members
            .iter()
            .enumerate()
            .map(|(i, m)| (m.as_slice(), i as f64))
            .collect();
        let pz = super::PackedZSet::from_sorted_unique_slice_borrowed(&zpairs);
        assert_eq!(pz.len(), 50);
        assert_eq!(pz.buf.len(), 50 * (1 + 5 + 1));
        assert_eq!(pz.buf.capacity(), pz.buf.len());
        for (i, (m, s)) in pz.iter().enumerate() {
            assert_eq!(m, members[i].as_slice());
            assert_eq!(s, i as f64);
        }

        // Cross-tier score updates (1B <-> 2B <-> 5B <-> 9B, -0.0, +/-Inf) match BTreeMap oracle.
        let mut z = super::PackedZSet::new();
        let mut oracle: std::collections::BTreeMap<Vec<u8>, f64> =
            std::collections::BTreeMap::new();
        let score_samples = [
            0.0_f64,
            -0.0,
            1.0,
            127.0,
            -1.0,
            -8192.0,
            8191.0,
            128.0,
            -8193.0,
            8192.0,
            100_000.0,
            i32::MIN as f64,
            i32::MAX as f64,
            (i32::MAX as f64) + 1.0,
            -1.5,
            0.125,
            1e30,
            f64::INFINITY,
            f64::NEG_INFINITY,
        ];
        let mut seed = 0x517c_c1b7_2722_0a95u64;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        for step in 0..400 {
            let member = format!("k{}", next() % 24).into_bytes();
            let score = score_samples[(next() as usize) % score_samples.len()];
            let canon = if score == 0.0 { 0.0 } else { score };
            if step % 9 == 0 {
                let removed = z.remove(&member);
                assert_eq!(removed, oracle.remove(&member).is_some());
            } else {
                z.insert(&member, score);
                oracle.insert(member, canon);
            }
            let mut expected: Vec<(&[u8], f64)> =
                oracle.iter().map(|(k, &s)| (k.as_slice(), s)).collect();
            expected.sort_by(|(am, ascore), (bm, bscore)| {
                ascore.total_cmp(bscore).then_with(|| am.cmp(bm))
            });
            let actual: Vec<(&[u8], f64)> = z.iter().collect();
            assert_eq!(actual.len(), expected.len());
            for ((am, ascore), (em, escore)) in actual.iter().zip(expected.iter()) {
                assert_eq!(am, em);
                assert_eq!(ascore.to_bits(), escore.to_bits());
            }
            for (rank, (em, escore)) in expected.iter().enumerate() {
                assert_eq!(z.get_score(em).map(f64::to_bits), Some(escore.to_bits()));
                assert_eq!(z.rank(em), Some(rank));
                assert_eq!(
                    z.rank_with_score(em).map(|(r, s)| (r, s.to_bits())),
                    Some((rank, escore.to_bits()))
                );
            }
        }

        // 50-element list: exact packed single-slab allocation on fresh-key pre-size.
        let (mut l, stays_packed) = super::ListValue::with_packed_capacity_for(&members);
        assert!(stays_packed);
        for m in &members {
            l.push_back_borrowed(m);
        }
        assert!(l.is_packed(), "expected Packed list, got {l:?}");
        assert_eq!(l.len(), 50);
        // 50 x 5B = 250B + 8B header = 258B -> 320B mimalloc slab!
        assert_eq!(l.allocated_heap_bytes(), 320);
    }

    #[test]
    fn bytes_eq_short_inline_matches_slice_eq_across_all_short_lengths() {
        for len in 0..=32usize {
            let base: Vec<u8> = (0..len)
                .map(|i| (i.wrapping_mul(37) ^ 0x5A) as u8)
                .collect();
            let same = base.clone();
            assert!(
                super::bytes_eq_short_inline(&base, &same),
                "equal len={len}"
            );
            for pos in 0..len {
                let mut mutated = base.clone();
                mutated[pos] ^= 0x01;
                assert!(
                    !super::bytes_eq_short_inline(&base, &mutated),
                    "single-bit diff at pos={pos} for len={len}"
                );
            }
            let mut longer = base.clone();
            longer.push(0);
            assert!(
                !super::bytes_eq_short_inline(&base, &longer),
                "length mismatch len={len} vs {}",
                len + 1
            );
        }
    }

    #[test]
    fn packed_stream_log_try_for_each_entry_fields_handles_stack_and_overflow_across_nodes() {
        let mut log = super::PackedStreamLog::new();
        // Push enough entries (> PACKED_STREAM_NODE_MAX_ENTRIES) so both `nodes` and `tail` are populated,
        // exercising 0, 1, 8 (exact stack cap), 9 (first overflow), and 20 fields per entry.
        let field_counts = [0usize, 1, 8, 9, 20, 2, 8, 12];
        for i in 0..140u64 {
            let nf = field_counts[(i as usize) % field_counts.len()];
            let pairs: Vec<(Vec<u8>, Vec<u8>)> = (0..nf)
                .map(|j| {
                    (
                        format!("f{j}").into_bytes(),
                        format!("v{i}_{j}").into_bytes(),
                    )
                })
                .collect();
            log.insert((1000 + i, 0), &pairs);
        }
        assert!(
            !log.nodes.is_empty() && log.tail.is_some(),
            "test must span both completed BTreeMap nodes and active tail"
        );

        type StreamEntryFields = ((u64, u64), Vec<(Vec<u8>, Vec<u8>)>);
        let expected: Vec<StreamEntryFields> = log
            .iter()
            .map(|(&id, fields)| (id, fields.to_pairs()))
            .collect();
        let mut visited: Vec<StreamEntryFields> = Vec::new();
        let res = log.try_for_each_entry_fields(|id, fields| {
            visited.push((
                id,
                fields
                    .iter()
                    .map(|&(f, v)| (f.to_vec(), v.to_vec()))
                    .collect(),
            ));
            Some(())
        });
        assert_eq!(res, Some(()));
        assert_eq!(visited, expected);

        // Verify early-exit `None` stops immediately without visiting remaining entries.
        let mut seen = 0usize;
        let stopped = log.try_for_each_entry_fields(|_, _| {
            seen += 1;
            if seen == 5 { None } else { Some(()) }
        });
        assert_eq!(stopped, None);
        assert_eq!(seen, 5);
    }
}
