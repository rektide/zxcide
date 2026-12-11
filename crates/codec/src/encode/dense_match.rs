//! Bounded hash-chain search and approximate bit-priced parsing for Dense.

use super::{Match, extend};
use crate::{DensePricing, Dictionary, dict::DenseSeed};
use std::ops::Range;

pub(super) const HASH_BITS: usize = 17;
const WINDOW: usize = 1 << 16;
const SEARCH_DEPTH: usize = 24;
pub(super) const SPAN: usize = 32 * 1024;
pub(super) const MIN_MATCH: usize = 5;
const LONG_MATCH: usize = 128;
const LONG_MATCH_TAIL: usize = 16;

// Scaled entropy costs (eighth-bits: 1.0 bit = 8 units). Charge two bytes
// per SPL offset (the final writer can still choose narrow offsets), plus an
// estimated token price. Over SPAN = 32 KiB, total path cost stays below
// 32768 * 11 * 8 = 2,883,584, well within u32::MAX.
pub(super) const COST_SHIFT: u32 = 3;
const COST_SCALE: u32 = 1 << COST_SHIFT;
const FLAT_LITERAL_COST: u32 = 7 * COST_SCALE;
pub(super) const RAW_LITERAL_COST: u32 = 8 * COST_SCALE;
pub(super) const MIN_LITERAL_COST: u32 = COST_SCALE;
pub(super) const MAX_LITERAL_COST: u32 = 11 * COST_SCALE;
const OFFSET_COST: u32 = 16 * COST_SCALE;
const INIT_TOKEN_COST: u32 = 5 * COST_SCALE;
const SEQUENCE_COST: u32 = OFFSET_COST + INIT_TOKEN_COST;
const INLINE_OVERHEAD_BYTES: usize = 128 + 4;
const DICT_OVERHEAD_BYTES: usize = 4;
const MIN_INLINE_HUFFMAN_BLOCK: usize = 256;
// Integer Huffman code lengths average ~0.5 bits above continuous Shannon
// entropy (-log2 p), plus PivCo's per-node BFS byte-alignment overhead.
const PIVCO_ENTROPY_BIAS: u32 = COST_SCALE / 2;

/// Extra per-worker scratch is about 1 MiB at capacity: hash heads, a
/// 64K-entry ring of predecessor deltas, DP states, and cached matches for a
/// 32 KiB parse span.
#[derive(Default)]
pub(super) struct Parser {
    pub(super) heads: Vec<u32>,
    pub(super) links: Vec<u16>,
    states: Vec<State>,
    candidates: Vec<Candidate>,
}

#[derive(Clone, Copy)]
struct State {
    bits: u32,
    len: u16, // incoming match length (bounded by SPAN), or zero for a literal
    off: u16,
}

#[derive(Clone, Copy)]
struct Candidate {
    len: u16, // longest match length at this position, or zero if none/skipped
    off: u16,
}

fn word(data: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(data[at..at + 4].try_into().unwrap())
}

impl Parser {
    fn insert(&mut self, at: usize, word: u32, fifth: u8) -> usize {
        let v = u64::from(word) | (u64::from(fifth) << 32);
        let key = (v.wrapping_mul(0x9e3779b185ebca87) >> (64 - HASH_BITS)) as usize;
        let prev = std::mem::replace(&mut self.heads[key], at as u32) as usize;
        // No link when the previous head is absent or will be out of reach
        // from any future position. An exact-window head is still returned.
        self.links[at & (WINDOW - 1)] = u16::try_from(at.saturating_sub(prev)).unwrap_or(0);
        prev
    }

    pub(super) fn reset_tables(&mut self) {
        self.heads.clear();
        self.heads.resize(1 << HASH_BITS, u32::MAX);
        crate::probe!({
            add("fill:dense heads (ff)", self.heads.len() * 4);
            if self.links.len() < WINDOW {
                add("zero:dense links", (WINDOW - self.links.len()) * 2);
            }
        });
        self.links.resize(WINDOW, 0);
    }

    pub(super) fn index(&mut self, data: &[u8], range: Range<usize>) {
        for at in range.start..range.end.min(data.len().saturating_sub(MIN_MATCH - 1)) {
            self.insert(at, word(data, at), data[at + 4]);
        }
    }

    pub(super) fn prepare_seed(&mut self, data: &[u8], dict: &Dictionary) {
        let prefix = dict.content.len();
        debug_assert!(prefix <= WINDOW);
        let interior = prefix.saturating_sub(MIN_MATCH - 1);
        let mut seeded_here = false;
        let seed = dict.dense_seed.get_or_init(|| {
            // Seed the current block's scratch too: the initializing worker need
            // not copy the snapshot back after making it.
            self.reset_tables();
            self.index(&dict.content, 0..interior);
            crate::probe!({
                add("index:dense dictionary prefix", interior * 6);
                add("copy:make dense seed", self.heads.len() * 4 + interior * 2);
            });
            seeded_here = true;
            DenseSeed {
                heads: Box::from(&self.heads[..]),
                links: Box::from(&self.links[..interior]),
            }
        });
        if !seeded_here {
            self.heads.clear();
            self.heads.extend_from_slice(&seed.heads);
            crate::probe!({
                if self.links.len() < WINDOW {
                    add("zero:dense links", (WINDOW - self.links.len()) * 2);
                }
                add("copy:dense seed", seed.heads.len() * 4 + seed.links.len() * 2);
            });
            self.links.resize(WINDOW, 0);
            self.links[..seed.links.len()].copy_from_slice(&seed.links);
        }
        // Apply the boundary entries last: these four five-byte keys straddle
        // into the current block's plaintext.
        self.index(data, interior..prefix);
        crate::probe!({ add("index:dense dictionary prefix", (prefix - interior) * 6) });
    }

    fn longest(&self, data: &[u8], at: usize, word_at: u32, mut prev: usize) -> (usize, u16) {
        let mut best = MIN_MATCH - 1;
        let mut off = 0;
        for _ in 0..SEARCH_DEPTH {
            if prev >= at || at - prev > WINDOW {
                break;
            }
            // A longer candidate must cover the first mismatch after `best`.
            if data[at + best] == data[prev + best] && word_at == word(data, prev) && data[at + 4] == data[prev + 4] {
                let len = MIN_MATCH + extend(data, at + MIN_MATCH, prev + MIN_MATCH);
                if len > best {
                    best = len;
                    off = (at - prev - 1) as u16;
                    if best >= LONG_MATCH || at + best == data.len() {
                        break;
                    }
                }
            }
            if at - prev == WINDOW {
                // The next link would be outside the window, and the ring
                // slot for `prev` was overwritten by the current insertion.
                break;
            }
            let delta = usize::from(self.links[prev & (WINDOW - 1)]);
            if delta == 0 {
                break;
            }
            prev -= delta;
        }
        (best, off)
    }

    pub(super) fn parse(
        &mut self,
        data: &[u8],
        prefix: usize,
        seed: Option<&Dictionary>,
        dict_lengths: Option<&[u8; 256]>,
        pricing: DensePricing,
        matches: &mut Vec<Match>,
    ) {
        zone!("Dense match finder");
        matches.clear();
        let n = data.len() - prefix;
        if n < MIN_MATCH {
            return;
        }
        let mut lit_costs = match pricing {
            DensePricing::Flat => [FLAT_LITERAL_COST; 256],
            DensePricing::Adaptive => literal_costs(&data[prefix..], dict_lengths),
            DensePricing::AdaptiveTokens => literal_costs_biased(&data[prefix..], dict_lengths, PIVCO_ENTROPY_BIAS),
        };
        let mut tok_costs = [INIT_TOKEN_COST; 256];
        if let Some(dict) = seed {
            self.prepare_seed(data, dict);
        } else {
            self.reset_tables();
            // History is [dict | block]. Include dictionary keys that straddle
            // the join: an overlapping match can keep copying from the output.
            self.index(data, 0..prefix);
            crate::probe!({
                if prefix > 0 {
                    add("index:dense dictionary prefix", prefix * 6);
                }
            });
        }

        let mut lit_freq = [0usize; 256];
        let mut lit_count = 0usize;
        let mut tok_freq = [0usize; 256];
        let mut tok_count = 0usize;
        let mut start = 0;
        while start < n {
            let end = (start + SPAN).min(n);
            let ll = matches.last().map_or(start, |m| start - (m.at + m.len));
            self.find_candidates(data, prefix + start, prefix + end);
            match pricing {
                DensePricing::Flat => {
                    self.dp_span_flat(prefix + start, prefix + end, ll);
                }
                DensePricing::Adaptive => {
                    self.dp_span(data, prefix + start, prefix + end, ll, &lit_costs);

                    // Refine literal prices from the first span's actual post-LZ
                    // literals: bytes removed by long matches no longer skew the
                    // histogram, and small literal streams accurately price as raw.
                    if start == 0 {
                        let mut span_freq = [0usize; 256];
                        let mut span_lits = 0usize;
                        let mut pos = end - start;
                        while pos != 0 {
                            let prev = self.states[pos];
                            if prev.len == 0 {
                                pos -= 1;
                                span_freq[usize::from(data[prefix + start + pos])] += 1;
                                span_lits += 1;
                            } else {
                                pos -= usize::from(prev.len);
                            }
                        }
                        let refined = literal_costs_from_freq(&span_freq, span_lits, dict_lengths);
                        if refined != lit_costs {
                            lit_costs = refined;
                            self.dp_span(data, prefix + start, prefix + end, ll, &lit_costs);
                        }
                    }
                }
                DensePricing::AdaptiveTokens => {
                    if start == 0 {
                        self.dp_span(data, prefix + start, prefix + end, ll, &lit_costs);
                        let (span_lit_freq, span_lits, span_tok_freq, span_toks) =
                            self.collect_span_stats(data, prefix + start, end - start, ll);
                        let overhead = scaled_inline_overhead(end, n);
                        let refined_lit = literal_costs_from_freq_tuned(
                            &span_lit_freq,
                            span_lits,
                            dict_lengths,
                            overhead,
                            PIVCO_ENTROPY_BIAS,
                        );
                        let refined_tok =
                            token_costs_from_freq(&span_tok_freq, span_toks, overhead, PIVCO_ENTROPY_BIAS);
                        if refined_lit != lit_costs || refined_tok != tok_costs {
                            lit_costs = refined_lit;
                            tok_costs = refined_tok;
                            self.dp_span_tokens(data, prefix + start, prefix + end, ll, &lit_costs, &tok_costs);
                        }
                    } else {
                        self.dp_span_tokens(data, prefix + start, prefix + end, ll, &lit_costs, &tok_costs);
                    }
                }
            }

            let prior_matches = matches.len();
            let mut pos = end - start;
            while pos != 0 {
                let prev = self.states[pos];
                if prev.len == 0 {
                    pos -= 1;
                    if pricing != DensePricing::Flat {
                        lit_freq[usize::from(data[prefix + start + pos])] += 1;
                        lit_count += 1;
                    }
                } else {
                    let len = usize::from(prev.len);
                    pos -= len;
                    matches.push(Match {
                        at: start + pos,
                        len,
                        off: prev.off,
                    });
                }
            }
            matches[prior_matches..].reverse();

            start = end;
            if let Some(last) = matches.last_mut().filter(|m| m.at + m.len == end) {
                // Don't force a sequence break at the scratch boundary if
                // the chosen final match can continue at the same offset.
                let at = prefix + end;
                let more = extend(data, at, at - (usize::from(last.off) + 1));
                last.len += more;
                start += more;
                self.index(data, at..at + more);
            }
            if pricing == DensePricing::AdaptiveTokens && start < n {
                let mut prev_end = if prior_matches == 0 {
                    0
                } else {
                    let prev_m = matches[prior_matches - 1];
                    prev_m.at + prev_m.len
                };
                for m in &matches[prior_matches..] {
                    let m_ll = m.at - prev_end;
                    let tok = ((m_ll.min(15) as u8) << 4) | ((m.len - MIN_MATCH).min(15) as u8);
                    tok_freq[usize::from(tok)] += 1;
                    tok_count += 1;
                    prev_end = m.at + m.len;
                }
                let overhead = scaled_inline_overhead(start, n);
                lit_costs =
                    literal_costs_from_freq_tuned(&lit_freq, lit_count, dict_lengths, overhead, PIVCO_ENTROPY_BIAS);
                tok_costs = token_costs_from_freq(&tok_freq, tok_count, overhead, PIVCO_ENTROPY_BIAS);
            } else if pricing == DensePricing::Adaptive && start < n {
                lit_costs = literal_costs_from_freq(&lit_freq, lit_count, dict_lengths);
            }
        }
    }

    fn collect_span_stats(
        &self,
        data: &[u8],
        base: usize,
        span_len: usize,
        initial_ll: usize,
    ) -> ([usize; 256], usize, [usize; 256], usize) {
        let mut lit_freq = [0usize; 256];
        let mut lit_count = 0usize;
        let mut tok_freq = [0usize; 256];
        let mut tok_count = 0usize;
        let mut pending_ml: Option<u8> = None;
        let mut run = 0usize;
        let mut pos = span_len;
        while pos != 0 {
            let prev = self.states[pos];
            if prev.len == 0 {
                pos -= 1;
                lit_freq[usize::from(data[base + pos])] += 1;
                lit_count += 1;
                run += 1;
            } else {
                if let Some(ml_nib) = pending_ml {
                    let tok = ((run.min(15) as u8) << 4) | ml_nib;
                    tok_freq[usize::from(tok)] += 1;
                    tok_count += 1;
                }
                let len = usize::from(prev.len);
                pending_ml = Some((len - MIN_MATCH).min(15) as u8);
                run = 0;
                pos -= len;
            }
        }
        if let Some(ml_nib) = pending_ml {
            let tok = (((initial_ll + run).min(15) as u8) << 4) | ml_nib;
            tok_freq[usize::from(tok)] += 1;
            tok_count += 1;
        }
        (lit_freq, lit_count, tok_freq, tok_count)
    }

    fn find_candidates(&mut self, data: &[u8], start: usize, end: usize) {
        let n = end - start;
        self.candidates.clear();
        self.candidates.reserve_exact(n);
        let mut skip_until = 0;
        for pos in 0..n {
            let at = start + pos;
            let mut cand = Candidate { len: 0, off: 0 };
            if data.len() - at >= MIN_MATCH {
                let w = word(data, at);
                let prev = self.insert(at, w, data[at + 4]);
                if pos >= skip_until && n - pos >= MIN_MATCH {
                    let (max_len, off) = self.longest(&data[..end], at, w, prev);
                    if max_len >= MIN_MATCH {
                        cand = Candidate {
                            len: max_len as u16,
                            off,
                        };
                        if max_len >= LONG_MATCH {
                            // The relaxed edges already cover the long match. Avoid
                            // repeatedly extending across the same long run; leave the
                            // last few positions eligible to find a better continuation.
                            // Skipped positions still enter the history chains above.
                            skip_until = pos + max_len - LONG_MATCH_TAIL;
                        }
                    }
                }
            }
            self.candidates.push(cand);
        }
    }

    fn dp_span_flat(&mut self, start: usize, end: usize, mut ll: usize) {
        let n = end - start;
        self.states.clear();
        self.states.reserve_exact(n + 1);
        self.states.resize(
            n + 1,
            State {
                bits: u32::MAX,
                len: 0,
                off: 0,
            },
        );
        self.states[0].bits = 0;
        for pos in 0..n {
            let current = self.states[pos];
            if pos != 0 {
                ll = if current.len == 0 { ll + 1 } else { 0 };
            }
            let lit_bits = current.bits + FLAT_LITERAL_COST;
            if lit_bits < self.states[pos + 1].bits {
                self.states[pos + 1] = State {
                    bits: lit_bits,
                    len: 0,
                    off: 0,
                };
            }
            let cand = self.candidates[pos];
            let max_len = usize::from(cand.len);
            if max_len < MIN_MATCH {
                continue;
            }

            let base = current.bits + SEQUENCE_COST + overflow_bits(ll, 15);
            for len in MIN_MATCH..=max_len {
                let bits = base + overflow_bits(len, MIN_MATCH + 15);
                let next = &mut self.states[pos + len];
                if bits < next.bits {
                    *next = State {
                        bits,
                        len: len as u16,
                        off: cand.off,
                    };
                }
            }
        }
    }

    fn dp_span(&mut self, data: &[u8], start: usize, end: usize, mut ll: usize, lit_costs: &[u32; 256]) {
        let n = end - start;
        self.states.clear();
        self.states.reserve_exact(n + 1);
        self.states.resize(
            n + 1,
            State {
                bits: u32::MAX,
                len: 0,
                off: 0,
            },
        );
        self.states[0].bits = 0;
        for pos in 0..n {
            let at = start + pos;
            let current = self.states[pos];
            if pos != 0 {
                // A literal state can only have come from the previous byte.
                ll = if current.len == 0 { ll + 1 } else { 0 };
            }
            let lit_bits = current.bits + lit_costs[usize::from(data[at])];
            if lit_bits < self.states[pos + 1].bits {
                self.states[pos + 1] = State {
                    bits: lit_bits,
                    len: 0,
                    off: 0,
                };
            }
            let cand = self.candidates[pos];
            let max_len = usize::from(cand.len);
            if max_len < MIN_MATCH {
                continue;
            }

            // Keep the least estimated cost per endpoint. Allow shortening a
            // match to reach a better next match. Literal-run prices use only
            // the winning path, not every possible run length at this byte.
            let base = current.bits + SEQUENCE_COST + overflow_bits(ll, 15);
            for len in MIN_MATCH..=max_len {
                let bits = base + overflow_bits(len, MIN_MATCH + 15);
                let next = &mut self.states[pos + len];
                if bits < next.bits {
                    *next = State {
                        bits,
                        len: len as u16,
                        off: cand.off,
                    };
                }
            }
        }
    }

    fn dp_span_tokens(
        &mut self,
        data: &[u8],
        start: usize,
        end: usize,
        mut ll: usize,
        lit_costs: &[u32; 256],
        tok_costs: &[u32; 256],
    ) {
        let n = end - start;
        self.states.clear();
        self.states.reserve_exact(n + 1);
        self.states.resize(
            n + 1,
            State {
                bits: u32::MAX,
                len: 0,
                off: 0,
            },
        );
        self.states[0].bits = 0;
        for pos in 0..n {
            let at = start + pos;
            let current = self.states[pos];
            if pos != 0 {
                ll = if current.len == 0 { ll + 1 } else { 0 };
            }
            let lit_bits = current.bits + lit_costs[usize::from(data[at])];
            if lit_bits < self.states[pos + 1].bits {
                self.states[pos + 1] = State {
                    bits: lit_bits,
                    len: 0,
                    off: 0,
                };
            }
            let cand = self.candidates[pos];
            let max_len = usize::from(cand.len);
            if max_len < MIN_MATCH {
                continue;
            }

            let ll_hi = ll.min(15) << 4;
            let base = current.bits + OFFSET_COST + overflow_bits(ll, 15);
            for len in MIN_MATCH..=max_len {
                let tok = ll_hi | (len - MIN_MATCH).min(15);
                let bits = base + tok_costs[tok] + overflow_bits(len, MIN_MATCH + 15);
                let next = &mut self.states[pos + len];
                if bits < next.bits {
                    *next = State {
                        bits,
                        len: len as u16,
                        off: cand.off,
                    };
                }
            }
        }
    }
}

fn scaled_inline_overhead(covered: usize, total: usize) -> usize {
    if total == 0 || covered >= total {
        INLINE_OVERHEAD_BYTES
    } else {
        (INLINE_OVERHEAD_BYTES * covered).div_ceil(total)
    }
}

/// Deterministic Q8 (1/256-bit) log2 approximation using a 16-segment
/// piecewise linear table. Exact at powers of two; max error < 0.005 bits.
pub(super) fn log2_q8(x: u64) -> u32 {
    debug_assert!(x > 0);
    const LUT: [u32; 17] = [
        0, 22, 44, 63, 82, 100, 118, 134, 150, 165, 179, 193, 207, 220, 232, 244, 256,
    ];
    let k = x.ilog2();
    let norm = x << (63 - k);
    let idx = ((norm >> 59) & 15) as usize;
    let t = ((norm >> 51) & 255) as u32;
    let lo = LUT[idx];
    let hi = LUT[idx + 1];
    (k << 8) + lo + (((hi - lo) * t + 128) >> 8)
}

/// Estimate per-symbol literal costs in scaled eighth-bits for `plain`,
/// choosing among raw literals, inline PivCo-Huffman, and any shared
/// dictionary Huffman table.
pub(super) fn literal_costs(plain: &[u8], dict_lengths: Option<&[u8; 256]>) -> [u32; 256] {
    if plain.is_empty() || (plain.len() <= MIN_INLINE_HUFFMAN_BLOCK && dict_lengths.is_none()) {
        return [RAW_LITERAL_COST; 256];
    }
    let mut freq = [0usize; 256];
    for &b in plain {
        freq[usize::from(b)] += 1;
    }
    literal_costs_from_freq(&freq, plain.len(), dict_lengths)
}

fn literal_costs_biased(plain: &[u8], dict_lengths: Option<&[u8; 256]>, bias: u32) -> [u32; 256] {
    if plain.is_empty() || (plain.len() <= MIN_INLINE_HUFFMAN_BLOCK && dict_lengths.is_none()) {
        return [RAW_LITERAL_COST; 256];
    }
    let mut freq = [0usize; 256];
    for &b in plain {
        freq[usize::from(b)] += 1;
    }
    literal_costs_from_freq_tuned(&freq, plain.len(), dict_lengths, INLINE_OVERHEAD_BYTES, bias)
}

fn literal_costs_from_freq(freq: &[usize; 256], total: usize, dict_lengths: Option<&[u8; 256]>) -> [u32; 256] {
    if total == 0 || (total <= MIN_INLINE_HUFFMAN_BLOCK && dict_lengths.is_none()) {
        return [RAW_LITERAL_COST; 256];
    }

    let mut best_total = total as u64 * u64::from(RAW_LITERAL_COST);
    let mut best_costs = [RAW_LITERAL_COST; 256];

    if total > MIN_INLINE_HUFFMAN_BLOCK {
        let log_total = log2_q8(total as u64);
        let mut inline_costs = [RAW_LITERAL_COST; 256];
        let mut inline_total = (INLINE_OVERHEAD_BYTES as u64 * 8) << COST_SHIFT;
        for (sym, &count) in freq.iter().enumerate() {
            if count != 0 {
                let diff = log_total.saturating_sub(log2_q8(count as u64));
                let q3 = (diff + (1 << (8 - COST_SHIFT - 1))) >> (8 - COST_SHIFT);
                let cost = q3.clamp(MIN_LITERAL_COST, MAX_LITERAL_COST);
                inline_costs[sym] = cost;
                inline_total += count as u64 * u64::from(cost);
            }
        }
        if inline_total < best_total {
            best_total = inline_total;
            best_costs = inline_costs;
        }
    }

    if let Some(dl) = dict_lengths {
        let mut dict_costs = [MAX_LITERAL_COST; 256];
        let mut dict_total = (DICT_OVERHEAD_BYTES as u64 * 8) << COST_SHIFT;
        for (sym, (&count, &len)) in freq.iter().zip(dl.iter()).enumerate() {
            let cost = if len != 0 {
                u32::from(len) << COST_SHIFT
            } else {
                MAX_LITERAL_COST
            };
            dict_costs[sym] = cost;
            if count != 0 {
                dict_total += count as u64 * u64::from(cost);
            }
        }
        if dict_total < best_total {
            best_costs = dict_costs;
        }
    }

    best_costs
}

fn literal_costs_from_freq_tuned(
    freq: &[usize; 256],
    total: usize,
    dict_lengths: Option<&[u8; 256]>,
    inline_overhead_bytes: usize,
    bias: u32,
) -> [u32; 256] {
    if total == 0 || (total <= inline_overhead_bytes && dict_lengths.is_none()) {
        return [RAW_LITERAL_COST; 256];
    }

    let mut best_total = total as u64 * u64::from(RAW_LITERAL_COST);
    let mut best_costs = [RAW_LITERAL_COST; 256];

    if total > inline_overhead_bytes {
        let log_total = log2_q8(total as u64);
        let unseen_q3 = (log2_q8((total + 1) as u64) + (1 << (8 - COST_SHIFT - 1))) >> (8 - COST_SHIFT);
        let unseen_cost = (unseen_q3 + bias).clamp(RAW_LITERAL_COST, MAX_LITERAL_COST);
        let mut inline_costs = [unseen_cost; 256];
        let mut inline_total = (inline_overhead_bytes as u64 * 8) << COST_SHIFT;
        for (sym, &count) in freq.iter().enumerate() {
            if count != 0 {
                let diff = log_total.saturating_sub(log2_q8(count as u64));
                let q3 = (diff + (1 << (8 - COST_SHIFT - 1))) >> (8 - COST_SHIFT);
                let cost = (q3 + bias).clamp(MIN_LITERAL_COST, MAX_LITERAL_COST);
                inline_costs[sym] = cost;
                inline_total += count as u64 * u64::from(cost);
            }
        }
        if inline_total < best_total {
            best_total = inline_total;
            best_costs = inline_costs;
        }
    }

    if let Some(dl) = dict_lengths {
        let mut dict_costs = [MAX_LITERAL_COST; 256];
        let mut dict_total = (DICT_OVERHEAD_BYTES as u64 * 8) << COST_SHIFT;
        for (sym, (&count, &len)) in freq.iter().zip(dl.iter()).enumerate() {
            let cost = if len != 0 {
                u32::from(len) << COST_SHIFT
            } else {
                MAX_LITERAL_COST
            };
            dict_costs[sym] = cost;
            if count != 0 {
                dict_total += count as u64 * u64::from(cost);
            }
        }
        if dict_total < best_total {
            best_costs = dict_costs;
        }
    }

    best_costs
}

pub(super) fn token_costs_from_freq(
    freq: &[usize; 256],
    total: usize,
    inline_overhead_bytes: usize,
    bias: u32,
) -> [u32; 256] {
    if total == 0 {
        return [INIT_TOKEN_COST; 256];
    }
    if total <= inline_overhead_bytes {
        return [RAW_LITERAL_COST; 256];
    }
    let raw_total = total as u64 * u64::from(RAW_LITERAL_COST);
    let log_total = log2_q8(total as u64);
    let unseen_q3 = (log2_q8((total + 1) as u64) + (1 << (8 - COST_SHIFT - 1))) >> (8 - COST_SHIFT);
    let unseen_cost = (unseen_q3 + bias).clamp(RAW_LITERAL_COST, MAX_LITERAL_COST);
    let mut inline_costs = [unseen_cost; 256];
    let mut inline_total = (inline_overhead_bytes as u64 * 8) << COST_SHIFT;
    for (sym, &count) in freq.iter().enumerate() {
        if count != 0 {
            let diff = log_total.saturating_sub(log2_q8(count as u64));
            let q3 = (diff + (1 << (8 - COST_SHIFT - 1))) >> (8 - COST_SHIFT);
            let cost = (q3 + bias).clamp(MIN_LITERAL_COST, MAX_LITERAL_COST);
            inline_costs[sym] = cost;
            inline_total += count as u64 * u64::from(cost);
        }
    }
    if inline_total < raw_total {
        inline_costs
    } else {
        [RAW_LITERAL_COST; 256]
    }
}

fn overflow_bits(len: usize, start: usize) -> u32 {
    if len < start {
        0
    } else if len < start + 128 {
        8 << COST_SHIFT
    } else if len < start + 16384 {
        16 << COST_SHIFT
    } else {
        24 << COST_SHIFT
    }
}
