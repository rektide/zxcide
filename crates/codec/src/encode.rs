//! Independent block encoding with a 64 KiB match window.
use crate::{Dictionary, EncodeOptions, Mode, wire::checksum};
use std::sync::atomic::{AtomicUsize, Ordering};

mod dense_match;

const MATCH_SLOTS: usize = 65536;
const MIN_SEED_DICTIONARY: usize = 16 * 1024;
const MAX_SEEDED_BLOCK_LOG: u8 = 14;
const MAX_SEEDED_DENSE_BLOCK_LOG: u8 = 16;
const FIRST_SEEDED_INDEX: u64 = 16;
const MIN_MATCH: usize = 5;
const INLINE_MATCH_MAX: usize = 19;
// Cap the inline piece count emitted for any single split match. Very long or
// small-distance matches would otherwise fan out into dozens of tokens and
// offsets, hurting decode throughput. Mode::Dense Huffman-codes the token
// stream, so each extra piece also adds an entropy decode and uses a tighter
// cap than raw-token Mode::Split.
const MAX_SPLIT_PIECES: usize = 4;
const MAX_DENSE_SPLIT_PIECES: usize = 2;

#[cfg(test)]
mod tests;

#[derive(Clone, Copy)]
struct Match {
    at: usize,
    len: usize,
    off: u16,
}

/// Reusable compression scratch for independent data blocks.
#[derive(Default)]
pub struct BlockEncoder {
    table: Vec<u32>,
    dense_match: dense_match::Parser,
    matches: Vec<Match>,
    history: Vec<u8>,
    history_dict: Option<u64>,
    payload: Vec<u8>,
    dense: Vec<u8>,
    split_matches: Vec<Match>,
    split_order: Vec<(usize, usize)>,
    split_selected: Vec<bool>,
    split_payload: Vec<u8>,
}

/// One encoded block, borrowing the source/scratch or owning its payload.
pub struct EncodedBlock<B> {
    pub(crate) kind: u8,
    pub(crate) payload: B,
    pub(crate) plain_len: usize,
    pub(crate) checksum: Option<u32>,
}

impl<B> EncodedBlock<B> {
    /// Reclaim the backing buffer after an ordered write.
    pub fn into_payload(self) -> B {
        self.payload
    }
}

fn key(data: &[u8], i: usize) -> usize {
    (u32::from_le_bytes(data[i..i + 4].try_into().unwrap()).wrapping_mul(0x9e3779b1) >> 16) as usize
}
fn reset_table(table: &mut Vec<u32>) {
    table.clear();
    table.resize(MATCH_SLOTS, u32::MAX);
    crate::probe!({ add("fill:match table (ff)", table.len() * 4) });
}

fn seed_prefix(data: &[u8], range: std::ops::Range<usize>, table: &mut [u32]) {
    crate::probe!({ add("index:dictionary prefix", range.len() * 4) });
    for i in range {
        table[key(data, i)] = i as u32;
    }
}

fn should_seed(seed_ready: bool, uses: &AtomicUsize, index: u64) -> bool {
    seed_ready || index >= FIRST_SEEDED_INDEX || uses.fetch_add(1, Ordering::Relaxed) >= FIRST_SEEDED_INDEX as usize
}

fn prepare_seed(data: &[u8], dict: &Dictionary, table: &mut Vec<u32>) {
    let prefix = dict.content.len();
    let interior = prefix.saturating_sub(3);
    let mut seeded_here = false;
    let seed = dict.match_seed.get_or_init(|| {
        // Seed the current block's scratch too: the initializing worker need
        // not copy the snapshot back after making it.
        reset_table(table);
        seed_prefix(data, 0..interior, table);
        seeded_here = true;
        crate::probe!({ add("copy:make match table seed", table.len() * 4) });
        Box::from(&table[..])
    });
    if !seeded_here {
        table.clear();
        table.extend_from_slice(seed);
        crate::probe!({ add("copy:match table seed", seed.len() * 4) });
    }
    // Apply the latest entries last, including collisions with the snapshot.
    // These three four-byte keys use one, two or three current plaintext bytes.
    seed_prefix(data, interior..prefix, table);
}

/// Count matching bytes starting at `at` and `prev` within `data`.
///
/// Peels off the first 8-byte little-endian word comparison inline using XOR
/// and `trailing_zeros() / 8`, so matches that diverge within 8 bytes (total
/// match length `< 13` after the 5-byte prefix check) return immediately
/// without entering the continuation loop.
#[inline(always)]
pub(super) fn extend(data: &[u8], at: usize, prev: usize) -> usize {
    if at + 8 <= data.len() && prev + 8 <= data.len() {
        let a = u64::from_le_bytes(data[at..at + 8].try_into().unwrap());
        let b = u64::from_le_bytes(data[prev..prev + 8].try_into().unwrap());
        let diff = a ^ b;
        if diff != 0 {
            return diff.trailing_zeros() as usize / 8;
        }
        return 8 + extend_rest(data, at + 8, prev + 8);
    }
    extend_rest(data, at, prev)
}

/// Continue a match extension past the peeled first 8-byte word (or within 8
/// bytes of the end of `data`).
///
/// Deliberately left without `#[cold]` or `#[inline(never)]`: extensions of
/// `>= 8` bytes are common on structured and repetitive inputs (30–54% of
/// `extend` calls across corpora such as `nci`, `xml`, `samba`, and JSON
/// logs), so letting LLVM inline the loop into hot callers avoids millions of
/// function calls while preserving the peeled first-word fast exit.
fn extend_rest(data: &[u8], mut at: usize, mut prev: usize) -> usize {
    let start = at;
    while at + 8 <= data.len() && prev + 8 <= data.len() {
        let a = u64::from_le_bytes(data[at..at + 8].try_into().unwrap());
        let b = u64::from_le_bytes(data[prev..prev + 8].try_into().unwrap());
        let diff = a ^ b;
        if diff != 0 {
            return at - start + diff.trailing_zeros() as usize / 8;
        }
        at += 8;
        prev += 8;
    }
    while at < data.len() && prev < data.len() && data[at] == data[prev] {
        at += 1;
        prev += 1;
    }
    at - start
}

fn parse(data: &[u8], prefix: usize, seed: Option<&Dictionary>, table: &mut Vec<u32>, matches: &mut Vec<Match>) {
    zone!("match finder");
    if let Some(dict) = seed {
        prepare_seed(data, dict, table);
    } else {
        reset_table(table);
        seed_prefix(data, 0..prefix.min(data.len().saturating_sub(4)), table);
    }
    matches.clear();
    let mut i = prefix;
    while i + 5 <= data.len() {
        let slot = &mut table[key(data, i)];
        let p = std::mem::replace(slot, i as u32) as usize;
        if p >= i || i - p > 65536 || data[p..p + 5] != data[i..i + 5] {
            i += 1;
            continue;
        }
        let len = 5 + extend(data, i + 5, p + 5);
        matches.push(Match {
            at: i - prefix,
            len,
            off: (i - p - 1) as u16,
        });
        i += len;
    }
}
fn varint(out: &mut Vec<u8>, n: usize) {
    if n < 128 {
        out.push(n as u8)
    } else if n < 16384 {
        out.extend([(n as u8 & 63) | 128, (n >> 6) as u8])
    } else {
        out.extend([(n as u8 & 31) | 192, (n >> 5) as u8, (n >> 13) as u8])
    }
}

fn varint_len(n: usize) -> usize {
    if n < 128 {
        1
    } else if n < 16384 {
        2
    } else {
        3
    }
}

fn split_plan(m: Match, max_pieces: usize) -> Option<(usize, usize)> {
    if m.len <= INLINE_MATCH_MAX {
        return None;
    }
    let dist = usize::from(m.off) + 1;
    if dist < MIN_MATCH {
        return None;
    }
    let cap = dist.min(INLINE_MATCH_MAX);
    let pieces = m.len.div_ceil(cap);
    if pieces > max_pieces || pieces * MIN_MATCH > m.len {
        return None;
    }
    Some((cap, pieces))
}

fn push_split_match(out: &mut Vec<Match>, m: Match, cap: usize, pieces: usize) {
    let mut at = m.at;
    let mut rem = m.len;
    for left in (1..=pieces).rev() {
        let len = cap.min(rem - MIN_MATCH * (left - 1));
        out.push(Match { at, len, off: m.off });
        at += len;
        rem -= len;
    }
    debug_assert_eq!(rem, 0);
}

fn serialize_sequences(
    plain: &[u8],
    matches: &[Match],
    opt: EncodeOptions<'_>,
    lit_count: usize,
    narrow: bool,
    out: &mut Vec<u8>,
    dense: &mut Vec<u8>,
) {
    let packed = matches!(opt.mode, Mode::Packed);
    let mask = if packed { 255 } else { 15 };
    out.clear();
    out.extend((matches.len() as u32).to_le_bytes());
    out.extend((lit_count as u32).to_le_bytes());
    out.extend([0, 0, 0, narrow as u8]);
    let mut last = 0;
    for m in matches {
        out.extend_from_slice(&plain[last..m.at]);
        last = m.at + m.len;
    }
    out.extend_from_slice(&plain[last..]);
    crate::probe!({ add("copy:candidate literals", lit_count) });
    let mut end_lit = out.len();
    last = 0;
    for m in matches {
        let ll = (m.at - last).min(mask) as u8;
        let ml = (m.len - 5).min(mask) as u8;
        if packed {
            out.extend(m.off.to_le_bytes());
            out.extend([ml, ll]);
        } else {
            out.push(ll << 4 | ml);
        }
        last = m.at + m.len;
    }
    if !packed {
        for m in matches {
            if narrow {
                out.push(m.off as u8);
            } else {
                out.extend(m.off.to_le_bytes());
            }
        }
    }
    last = 0;
    for m in matches {
        if m.at - last >= mask {
            varint(out, m.at - last - mask);
        }
        if m.len - 5 >= mask {
            varint(out, m.len - 5 - mask);
        }
        last = m.at + m.len;
    }
    if matches!(opt.mode, Mode::Dense) {
        let ns = matches.len();
        let (le, lit) = crate::entropy::best(&out[12..end_lit], true, opt.dictionary);
        let (te, tok) = crate::entropy::best(&out[end_lit..end_lit + ns], false, None);
        if le != 0 || te != 0 {
            dense.clear();
            dense.extend_from_slice(&out[..12]);
            dense[8] = le;
            dense[9] = te;
            if le != 0 {
                dense.extend((lit.len() as u32).to_le_bytes());
            }
            if te != 0 {
                dense.extend((tok.len() as u32).to_le_bytes());
            }
            dense.extend_from_slice(&lit);
            let new_end = dense.len();
            dense.extend_from_slice(&tok);
            dense.extend_from_slice(&out[end_lit + ns..]);
            crate::probe!({
                add(
                    "copy:dense assembly",
                    12 + lit.len() + tok.len() + out.len() - end_lit - ns,
                );
            });
            end_lit = new_end;
            std::mem::swap(dense, out);
        }
    }
    if out.len() < end_lit + 32 {
        crate::probe!({ add("zero:slack", end_lit + 32 - out.len()) });
        out.resize(end_lit + 32, 0);
    }
}

impl BlockEncoder {
    /// Encode a block of at most the configured frame block size. `index` is
    /// its zero-based position within the frame (used as the checksum seed).
    pub fn encode<'a>(&'a mut self, plain: &'a [u8], opt: EncodeOptions<'_>, index: u64) -> EncodedBlock<&'a [u8]> {
        let (kind, payload) = self.block(plain, opt, index);
        EncodedBlock {
            kind,
            payload,
            plain_len: plain.len(),
            checksum: opt.checksum.then(|| checksum(plain, index)),
        }
    }

    /// Like [`Self::encode`], transferring a buffer instead of copying bytes
    /// out of the block scratch. The returned payload can be reused as input.
    pub fn encode_owned(&mut self, mut plain: Vec<u8>, opt: EncodeOptions<'_>, index: u64) -> EncodedBlock<Vec<u8>> {
        let EncodedBlock {
            kind,
            plain_len,
            checksum,
            ..
        } = self.encode(&plain, opt, index);
        if kind != 0 {
            std::mem::swap(&mut self.payload, &mut plain);
        }
        EncodedBlock {
            kind,
            payload: plain,
            plain_len,
            checksum,
        }
    }

    fn block<'a>(&'a mut self, plain: &'a [u8], opt: EncodeOptions<'_>, index: u64) -> (u8, &'a [u8]) {
        if plain.len() <= 44 {
            return (0, plain);
        }
        let EncodeOptions {
            mode,
            dense_pricing,
            dictionary: dict,
            block_log,
            favor_decode_speed,
            ..
        } = opt;
        let (input, prefix) = if let Some(d) = dict {
            let prefix = d.content.len();
            if self.history_dict == Some(d.uid) && self.history.len() >= prefix {
                self.history.truncate(prefix);
            } else {
                self.history_dict = None;
                self.history.clear();
                self.history.extend_from_slice(&d.content);
                self.history_dict = Some(d.uid);
                crate::probe!({ add("copy:history prefix", prefix) });
            }
            self.history.extend_from_slice(plain);
            crate::probe!({ add("copy:history plain", plain.len()) });
            (&self.history[..], prefix)
        } else {
            (plain, 0)
        };
        if matches!(mode, Mode::Dense) {
            let seed = dict.filter(|d| {
                block_log <= MAX_SEEDED_DENSE_BLOCK_LOG
                    && prefix >= MIN_SEED_DICTIONARY
                    && should_seed(d.dense_seed.get().is_some(), &d.dense_uses, index)
            });
            let dict_lengths = dict.and_then(|d| d.tree.as_ref()).map(crate::entropy::Tree::lengths);
            self.dense_match
                .parse(input, prefix, seed, dict_lengths, dense_pricing, &mut self.matches);
        } else {
            // Keep the single-slot parser and its shared dictionary snapshot
            // for the cheaper modes.
            let seed = dict.filter(|d| {
                block_log <= MAX_SEEDED_BLOCK_LOG
                    && prefix >= MIN_SEED_DICTIONARY
                    && should_seed(d.match_seed.get().is_some(), &d.match_uses, index)
            });
            parse(input, prefix, seed, &mut self.table, &mut self.matches);
        }
        if self.matches.is_empty() && !matches!(mode, Mode::Dense) {
            return (0, plain);
        }
        zone!("pack sequences");
        let packed = matches!(mode, Mode::Packed);
        let narrow = !packed && self.matches.iter().all(|m| m.off <= 255);
        let lit_count = plain.len() - self.matches.iter().map(|m| m.len).sum::<usize>();
        serialize_sequences(
            plain,
            &self.matches,
            opt,
            lit_count,
            narrow,
            &mut self.payload,
            &mut self.dense,
        );
        if self.payload.len() >= plain.len() {
            return (0, plain);
        }
        if !packed && let Some(pct) = favor_decode_speed.filter(|pct| (1..=100).contains(pct)) {
            self.try_split_spl(plain, opt, lit_count, narrow, pct);
        }
        (if packed { 2 } else { 1 }, &self.payload)
    }

    fn try_split_spl(&mut self, plain: &[u8], opt: EncodeOptions<'_>, lit_count: usize, narrow: bool, pct: u8) {
        let orig_size = self.payload.len();
        let max_len = ((orig_size as u64 * (100 + u64::from(pct))) / 100).min((plain.len() - 1) as u64) as usize;
        let budget = max_len.saturating_sub(orig_size);
        if budget == 0 {
            return;
        }
        let off_width = if narrow { 1 } else { 2 };
        let max_pieces = if matches!(opt.mode, Mode::Dense) {
            MAX_DENSE_SPLIT_PIECES
        } else {
            MAX_SPLIT_PIECES
        };
        self.split_order.clear();
        let mut total_cost = 0usize;
        for (idx, &m) in self.matches.iter().enumerate() {
            if let Some((_, pieces)) = split_plan(m, max_pieces) {
                let extra_pieces = pieces - 1;
                let cost = (extra_pieces * (1 + off_width)).saturating_sub(varint_len(m.len - 20));
                total_cost = total_cost.saturating_add(cost);
                self.split_order.push((cost, idx));
            }
        }
        if self.split_order.is_empty() {
            return;
        }
        self.split_matches.clear();
        if total_cost <= budget {
            for &m in &self.matches {
                if let Some((cap, pieces)) = split_plan(m, max_pieces) {
                    push_split_match(&mut self.split_matches, m, cap, pieces);
                } else {
                    self.split_matches.push(m);
                }
            }
        } else {
            self.split_order.sort_unstable();
            self.split_selected.clear();
            self.split_selected.resize(self.matches.len(), false);
            let mut spent = 0usize;
            let mut any = false;
            for &(cost, idx) in &self.split_order {
                if spent + cost > budget {
                    break;
                }
                spent += cost;
                self.split_selected[idx] = true;
                any = true;
            }
            if !any {
                return;
            }
            for (idx, &m) in self.matches.iter().enumerate() {
                if self.split_selected[idx]
                    && let Some((cap, pieces)) = split_plan(m, max_pieces)
                {
                    push_split_match(&mut self.split_matches, m, cap, pieces);
                } else {
                    self.split_matches.push(m);
                }
            }
        }
        serialize_sequences(
            plain,
            &self.split_matches,
            opt,
            lit_count,
            narrow,
            &mut self.split_payload,
            &mut self.dense,
        );
        if self.split_payload.len() <= max_len {
            std::mem::swap(&mut self.payload, &mut self.split_payload);
        }
    }
}
