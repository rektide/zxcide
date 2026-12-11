//! Bounded hash-chain search and bit-priced dynamic-programming parser for
//! [`crate::Mode::Dense`].
//!
//! # Architecture
//!
//! Each block is parsed in bounded [`SPAN`] (32 KiB) segments over a 64 KiB
//! sliding window ([`WINDOW`]):
//!
//! 1. **Indexing and candidate search ([`Parser::find_candidates`]):** A 17-bit
//!    multiplicative hash of five plaintext bytes indexes `heads` (`1 << 17`
//!    `u32` positions) backed by a 64 KiB ring of `u16` predecessor deltas
//!    (`links`). Walking at most `SEARCH_DEPTH` hops finds the longest match
//!    at each span position and records it in `candidates` (total scratch
//!    ~1 MiB per worker).
//! 2. **Separated forward DP (`dp_span_flat`, `dp_span`, `dp_span_tokens`):**
//!    Candidate search is intentionally decoupled from DP relaxation. Keeping
//!    random `heads`/`links` pointer-chasing in its own pass isolates branch-
//!    predictor history and preserves memory-level parallelism, whereas fusing
//!    the two phases regressed throughput by ~5–7.5% across benchmarks.
//! 3. **Backtracking and span-boundary extension:** Walking `dp_meta` backward
//!    recovers the minimum-cost sequence of literals and matches; a match
//!    ending right on a span boundary is greedily extended across the join
//!    before pricing updates for the next span.
//!
//! # Zero-`unsafe` Performance Invariants
//!
//! - **SoA DP storage (`dp_bits`, `dp_meta`):** Separating 32-bit costs from
//!   packed `(off << 16) | len` metadata halves per-span initialization traffic
//!   (only `dp_bits` is filled with `u32::MAX`; `dp_meta` is overwritten on
//!   every winning edge) and packs 16 cost entries per 64-byte cache line.
//! - **Branchless relaxation:** Both literal and match updates use
//!   [`std::hint::select_unpredictable`] (`cmov`/`csel`), avoiding data-
//!   dependent branch mispredictions across unpredictable DP tie-breaks.
//! - **Piecewise-constant overflow segments:** Above length 19 (`ML_OVERFLOW_1`),
//!   the SPL match-length nibble saturates at `15` (`ml_nib == 15`), so token
//!   cost is constant across `20..=max_len` and only the varint overflow length
//!   steps by +1 byte (+8 bits) at `20`, `148`, and `16404`. Splitting relaxation
//!   into `5..=19` plus piecewise-constant overflow tiers eliminates per-byte
//!   varint/nibble branching.
//! - **Fixed-size slice views and bitmasks:** Converting `heads` and `links`
//!   once per span to `&[u32; 1 << HASH_BITS]` / `&[u16; WINDOW]` and indexing
//!   with bitmasks (`& (WINDOW - 1)`, `k & 15`) proves bounds statically so
//!   LLVM elides inner-loop bounds checks under `#![forbid(unsafe_code)]`.
//!
//! # Fixed-Point Cost Model
//!
//! All path and symbol costs are scaled in eighth-bits (`COST_SHIFT = 3`,
//! `1.0 bit = 8 units`), keeping a 32 KiB span well below `u32::MAX`. Entropy
//! estimates use the deterministic integer [`log2_q8`] approximation plus
//! `PIVCO_ENTROPY_BIAS` (+0.5 bits) to account for integer Huffman code lengths
//! and PivCo's per-node BFS byte-alignment overhead.

use super::{Match, extend};
use crate::{DensePricing, Dictionary, dict::DenseSeed};
use std::ops::Range;

pub(super) const HASH_BITS: usize = 17;
const WINDOW: usize = 1 << 16;
const SEARCH_DEPTH: usize = 24;
pub(super) const SPAN: usize = 32 * 1024;
pub(super) const MIN_MATCH: usize = 5;
const ML_OVERFLOW_1: usize = MIN_MATCH + 15;
const ML_OVERFLOW_2: usize = ML_OVERFLOW_1 + 128;
const ML_OVERFLOW_3: usize = ML_OVERFLOW_1 + 16384;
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
    dp_bits: Vec<u32>,
    dp_meta: Vec<u32>, // low 16 bits: len (0 for literal), high 16 bits: off
    candidates: Vec<Candidate>,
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
    #[inline(always)]
    fn insert_in(heads: &mut [u32; 1 << HASH_BITS], links: &mut [u16; WINDOW], at: usize, word: u32, fifth: u8) -> u32 {
        let v = u64::from(word) | (u64::from(fifth) << 32);
        let key = (v.wrapping_mul(0x9e3779b185ebca87) >> (64 - HASH_BITS)) as usize;
        let prev = std::mem::replace(&mut heads[key], at as u32);
        // No link when the previous head is absent or will be out of reach
        // from any future position. An exact-window head is still returned.
        links[at & (WINDOW - 1)] = u16::try_from(at.saturating_sub(prev as usize)).unwrap_or(0);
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
        let end = range.end.min(data.len().saturating_sub(MIN_MATCH - 1));
        if range.start >= end {
            return;
        }
        let heads: &mut [u32; 1 << HASH_BITS] = (&mut self.heads[..1 << HASH_BITS]).try_into().unwrap();
        let links: &mut [u16; WINDOW] = (&mut self.links[..WINDOW]).try_into().unwrap();
        for at in range.start..end {
            Self::insert_in(heads, links, at, word(data, at), data[at + 4]);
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

    /// Walk up to `SEARCH_DEPTH` hash-chain links from `prev_u32` to find the
    /// longest match starting at `at` within the 64 KiB `WINDOW`.
    ///
    /// Returns `(best_len, encoded_offset)` where `best_len < MIN_MATCH` means
    /// no valid match was found.
    ///
    /// # Bounds-Check & Microarchitectural Invariants
    ///
    /// - The entry guard `(at as u64).wrapping_sub(prev_u32 as u64).wrapping_sub(1) >= WINDOW as u64`
    ///   rejects empty heads (`u32::MAX`), out-of-order positions (`prev >= at`),
    ///   and distances `> WINDOW` in a single unsigned comparison on both 32-bit
    ///   and 64-bit targets.
    /// - Accepting `links: &[u16; WINDOW]` lets LLVM elide the ring bounds check
    ///   for `links[prev & (WINDOW - 1)]`.
    /// - Hoisting `prefix = &data[..at + MIN_MATCH]` and `best_slice = &data[best..at + best]`
    ///   lets each hop reject shorter candidates with a single byte compare
    ///   (`best_slice[prev] == target`) before loading the 4-byte prefix word,
    ///   with all slice bounds proven from `prev < at`.
    #[inline(always)]
    fn longest_in(
        links: &[u16; WINDOW],
        data: &[u8],
        at: usize,
        word_at: u32,
        fifth: u8,
        prev_u32: u32,
    ) -> (usize, u16) {
        // Single unsigned wraparound check: valid iff `1 <= at - prev <= WINDOW`.
        if (at as u64).wrapping_sub(u64::from(prev_u32)).wrapping_sub(1) >= WINDOW as u64 {
            return (MIN_MATCH - 1, 0);
        }
        let mut prev = prev_u32 as usize;
        let min_prev = at.saturating_sub(WINDOW);
        let mut best = MIN_MATCH - 1;
        let mut off = 0;
        let mut target = fifth;
        let prefix = &data[..at + MIN_MATCH];
        let mut best_slice = &data[best..at + best];
        for _ in 0..SEARCH_DEPTH {
            // A longer candidate must match the byte just past `best` before we
            // bother verifying the 5-byte prefix and extending further.
            if best_slice[prev] == target && word(prefix, prev) == word_at && prefix[prev + 4] == fifth {
                let len = MIN_MATCH + extend(data, at + MIN_MATCH, prev + MIN_MATCH);
                if len > best {
                    best = len;
                    off = (at - prev - 1) as u16;
                    if best >= LONG_MATCH || at + best == data.len() {
                        break;
                    }
                    target = data[at + best];
                    best_slice = &data[best..at + best];
                }
            }
            if prev <= min_prev {
                // Either `prev == 0` (no older position) or `at - prev == WINDOW`
                // (next link would be outside the window and the ring slot for
                // `prev` was overwritten by the current insertion).
                break;
            }
            let delta = usize::from(links[prev & (WINDOW - 1)]);
            if delta == 0 || delta > prev - min_prev {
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
                            let len = usize::from(self.dp_meta[pos] as u16);
                            if len == 0 {
                                pos -= 1;
                                span_freq[usize::from(data[prefix + start + pos])] += 1;
                                span_lits += 1;
                            } else {
                                pos -= len;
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
                let meta = self.dp_meta[pos];
                let len = usize::from(meta as u16);
                if len == 0 {
                    pos -= 1;
                    if pricing != DensePricing::Flat {
                        lit_freq[usize::from(data[prefix + start + pos])] += 1;
                        lit_count += 1;
                    }
                } else {
                    pos -= len;
                    matches.push(Match {
                        at: start + pos,
                        len,
                        off: (meta >> 16) as u16,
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
            let len = usize::from(self.dp_meta[pos] as u16);
            if len == 0 {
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
        if self.candidates.len() < n {
            self.candidates.resize(n, Candidate { len: 0, off: 0 });
        }
        let candidates = &mut self.candidates[..n];
        let heads: &mut [u32; 1 << HASH_BITS] = (&mut self.heads[..1 << HASH_BITS]).try_into().unwrap();
        let links: &mut [u16; WINDOW] = (&mut self.links[..WINDOW]).try_into().unwrap();
        let span_data = &data[..end];
        let mut skip_until = 0;
        for (pos, slot) in candidates.iter_mut().enumerate() {
            let at = start + pos;
            let mut cand = Candidate { len: 0, off: 0 };
            if data.len() - at >= MIN_MATCH {
                let w = word(data, at);
                let fifth = data[at + 4];
                let prev = Self::insert_in(heads, links, at, w, fifth);
                if pos >= skip_until && n - pos >= MIN_MATCH {
                    let (max_len, off) = Self::longest_in(links, span_data, at, w, fifth, prev);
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
            *slot = cand;
        }
    }

    // Reset only `dp_bits` to `u32::MAX` (halving span-init write traffic): every
    // reachable `dp_meta[pos]` (`pos >= 1`) is written by a winning edge before
    // being read, so stale metadata from earlier spans is never observed.
    fn init_dp(&mut self, n: usize) {
        self.dp_bits.clear();
        self.dp_bits.reserve_exact(n + 1);
        self.dp_bits.resize(n + 1, u32::MAX);
        self.dp_bits[0] = 0;
        if self.dp_meta.len() < n + 1 {
            self.dp_meta.resize(n + 1, 0);
        }
    }

    fn dp_span_flat(&mut self, start: usize, end: usize, mut ll: usize) {
        let n = end - start;
        self.init_dp(n);
        let dp_bits = &mut self.dp_bits[..=n];
        let dp_meta = &mut self.dp_meta[..=n];
        let candidates = &self.candidates[..n];
        for (pos, &cand) in candidates.iter().enumerate() {
            let cur_bits = dp_bits[pos];
            if pos != 0 {
                ll = if (dp_meta[pos] as u16) == 0 { ll + 1 } else { 0 };
            }
            let lit_bits = cur_bits + FLAT_LITERAL_COST;
            let next_bits = dp_bits[pos + 1];
            let better = lit_bits < next_bits;
            dp_bits[pos + 1] = std::hint::select_unpredictable(better, lit_bits, next_bits);
            dp_meta[pos + 1] = std::hint::select_unpredictable(better, 0, dp_meta[pos + 1]);
            let max_len = usize::from(cand.len);
            if max_len < MIN_MATCH {
                continue;
            }

            let base = cur_bits + SEQUENCE_COST + overflow_bits(ll, 15);
            relax_match_const(
                &mut dp_bits[pos..=pos + max_len],
                &mut dp_meta[pos..=pos + max_len],
                base,
                max_len,
                cand.off,
            );
        }
    }

    fn dp_span(&mut self, data: &[u8], start: usize, end: usize, mut ll: usize, lit_costs: &[u32; 256]) {
        let n = end - start;
        self.init_dp(n);
        let dp_bits = &mut self.dp_bits[..=n];
        let dp_meta = &mut self.dp_meta[..=n];
        let candidates = &self.candidates[..n];
        let span_bytes = &data[start..end];
        for (pos, (&cand, &b)) in candidates.iter().zip(span_bytes).enumerate() {
            let cur_bits = dp_bits[pos];
            if pos != 0 {
                // A literal state can only have come from the previous byte.
                ll = if (dp_meta[pos] as u16) == 0 { ll + 1 } else { 0 };
            }
            let lit_bits = cur_bits + lit_costs[usize::from(b)];
            let next_bits = dp_bits[pos + 1];
            let better = lit_bits < next_bits;
            dp_bits[pos + 1] = std::hint::select_unpredictable(better, lit_bits, next_bits);
            dp_meta[pos + 1] = std::hint::select_unpredictable(better, 0, dp_meta[pos + 1]);
            let max_len = usize::from(cand.len);
            if max_len < MIN_MATCH {
                continue;
            }

            // Keep the least estimated cost per endpoint. Allow shortening a
            // match to reach a better next match. Literal-run prices use only
            // the winning path, not every possible run length at this byte.
            let base = cur_bits + SEQUENCE_COST + overflow_bits(ll, 15);
            relax_match_const(
                &mut dp_bits[pos..=pos + max_len],
                &mut dp_meta[pos..=pos + max_len],
                base,
                max_len,
                cand.off,
            );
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
        self.init_dp(n);
        let dp_bits = &mut self.dp_bits[..=n];
        let dp_meta = &mut self.dp_meta[..=n];
        let candidates = &self.candidates[..n];
        let span_bytes = &data[start..end];
        for (pos, (&cand, &b)) in candidates.iter().zip(span_bytes).enumerate() {
            let cur_bits = dp_bits[pos];
            if pos != 0 {
                ll = if (dp_meta[pos] as u16) == 0 { ll + 1 } else { 0 };
            }
            let lit_bits = cur_bits + lit_costs[usize::from(b)];
            let next_bits = dp_bits[pos + 1];
            let better = lit_bits < next_bits;
            dp_bits[pos + 1] = std::hint::select_unpredictable(better, lit_bits, next_bits);
            dp_meta[pos + 1] = std::hint::select_unpredictable(better, 0, dp_meta[pos + 1]);
            let max_len = usize::from(cand.len);
            if max_len < MIN_MATCH {
                continue;
            }

            let tok_row: &[u32; 16] = tok_costs[ll.min(15) << 4..][..16].try_into().unwrap();
            let base = cur_bits + OFFSET_COST + overflow_bits(ll, 15);
            relax_match_tokens(
                &mut dp_bits[pos..=pos + max_len],
                &mut dp_meta[pos..=pos + max_len],
                base,
                max_len,
                cand.off,
                tok_row,
            );
        }
    }
}

/// Relax DP states over `start_len..=end_len` when every length in the slice
/// shares the same estimated bit cost `bits`.
///
/// Uses [`std::hint::select_unpredictable`] so both cost and packed metadata
/// (`(off << 16) | len`) lower to branchless conditional moves (`cmov`/`csel`).
#[inline(always)]
fn relax_const_range(dp_bits: &mut [u32], dp_meta: &mut [u32], bits: u32, start_len: usize, end_len: usize, off: u16) {
    let meta_base = (u32::from(off) << 16) | (start_len as u32);
    for (k, (nb, nm)) in dp_bits[start_len..=end_len]
        .iter_mut()
        .zip(&mut dp_meta[start_len..=end_len])
        .enumerate()
    {
        let cur = *nb;
        let better = bits < cur;
        *nb = std::hint::select_unpredictable(better, bits, cur);
        *nm = std::hint::select_unpredictable(better, meta_base + k as u32, *nm);
    }
}

/// Relax match lengths `>= ML_OVERFLOW_1` (`20..=max_len`) across the three
/// piecewise-constant SPL match-length varint overflow tiers.
///
/// For every length `>= 20`, the SPL match-length nibble saturates at `15`
/// (`ml_nib == 15`), so token cost is invariant and folded into `base` by the
/// caller; only the varint overflow length steps by +1 byte (+8 bits) at
/// `ML_OVERFLOW_1` (20), `ML_OVERFLOW_2` (148), and `ML_OVERFLOW_3` (16404).
///
/// Deliberately left without `#[cold]` or `#[inline(never)]`: on repetitive
/// and structured corpora (`nci`, `xml`, `samba`, JSON logs), overflow matches
/// account for 18–54% of relaxations (24–53% of all DP relaxation iterations).
/// LLVM still outlines this three-tier helper on its own so hot `5..=19` loops
/// stay compact, without `#[cold]` penalizing caller register saves or branch
/// layout on long-match files.
fn relax_match_overflow(dp_bits: &mut [u32], dp_meta: &mut [u32], base: u32, max_len: usize, off: u16) {
    relax_const_range(
        dp_bits,
        dp_meta,
        base + (8 << COST_SHIFT),
        ML_OVERFLOW_1,
        max_len.min(ML_OVERFLOW_2 - 1),
        off,
    );
    if max_len >= ML_OVERFLOW_2 {
        relax_const_range(
            dp_bits,
            dp_meta,
            base + (16 << COST_SHIFT),
            ML_OVERFLOW_2,
            max_len.min(ML_OVERFLOW_3 - 1),
            off,
        );
        if max_len >= ML_OVERFLOW_3 {
            relax_const_range(dp_bits, dp_meta, base + (24 << COST_SHIFT), ML_OVERFLOW_3, max_len, off);
        }
    }
}

/// Relax all lengths `MIN_MATCH..=max_len` under a fixed per-sequence token
/// cost (used by [`DensePricing::Flat`], [`DensePricing::Adaptive`], and the
/// initial span pass of [`DensePricing::AdaptiveTokens`]).
#[inline(always)]
fn relax_match_const(dp_bits: &mut [u32], dp_meta: &mut [u32], base: u32, max_len: usize, off: u16) {
    // Lengths 5..=19 fit inline in `ml_nib = len - 5` with zero overflow bytes.
    relax_const_range(dp_bits, dp_meta, base, MIN_MATCH, max_len.min(ML_OVERFLOW_1 - 1), off);
    if max_len >= ML_OVERFLOW_1 {
        relax_match_overflow(dp_bits, dp_meta, base, max_len, off);
    }
}

/// Relax all lengths `MIN_MATCH..=max_len` using per-token `(ll_nib, ml_nib)`
/// costs from `tok_row` (fixed for the current literal-run nibble `ll.min(15)`).
///
/// Over `MIN_MATCH..=19` (`0 <= k <= 14`), masking with `k & 15` lets LLVM
/// elide the bounds check on `tok_row: &[u32; 16]`. Lengths `>= 20` all share
/// `ml_nib == 15`, so `base + tok_row[15]` is passed once into
/// [`relax_match_overflow`].
#[inline(always)]
fn relax_match_tokens(
    dp_bits: &mut [u32],
    dp_meta: &mut [u32],
    base: u32,
    max_len: usize,
    off: u16,
    tok_row: &[u32; 16],
) {
    let seg1_end = max_len.min(ML_OVERFLOW_1 - 1);
    let meta_base = (u32::from(off) << 16) | (MIN_MATCH as u32);
    for (k, (nb, nm)) in dp_bits[MIN_MATCH..=seg1_end]
        .iter_mut()
        .zip(&mut dp_meta[MIN_MATCH..=seg1_end])
        .enumerate()
    {
        // `seg1_end - MIN_MATCH <= 14`, so `k & 15 == k` and avoids a bounds check.
        let bits = base + tok_row[k & 15];
        let cur = *nb;
        let better = bits < cur;
        *nb = std::hint::select_unpredictable(better, bits, cur);
        *nm = std::hint::select_unpredictable(better, meta_base + k as u32, *nm);
    }
    if max_len >= ML_OVERFLOW_1 {
        // Above 19 bytes, `ml_nib` is fixed at 15 (`tok_row[15]`); only varint tiers change.
        relax_match_overflow(dp_bits, dp_meta, base + tok_row[15], max_len, off);
    }
}

/// Amortize the inline PivCo-Huffman header cost (`INLINE_OVERHEAD_BYTES`) over
/// the fraction of the block parsed so far (`covered / total`), preventing
/// early span refinements from over-penalizing Huffman coding on large blocks.
fn scaled_inline_overhead(covered: usize, total: usize) -> usize {
    if total == 0 || covered >= total {
        INLINE_OVERHEAD_BYTES
    } else {
        (INLINE_OVERHEAD_BYTES * covered).div_ceil(total)
    }
}

/// Deterministic Q8 (`1/256`-bit) `log2` approximation for `x > 0` using a
/// 16-segment piecewise-linear lookup table over the top 4 mantissa bits and
/// 8-bit interpolation over the next 8 bits.
///
/// Exact at powers of two with max error `< 0.005` bits, avoiding floating-
/// point rounding differences across platforms.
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

/// Estimate per-symbol literal costs in scaled eighth-bits from observed
/// frequencies `freq` (summing to `total`), picking the lowest-cost encoding
/// among raw 8-bit literals, inline PivCo-Huffman (charged
/// `inline_overhead_bytes` plus per-symbol `bias`), and any shared dictionary
/// Huffman table `dict_lengths`.
///
/// Unseen symbols receive a Laplace-style fallback of `log2(total + 1) + bias`
/// clamped to `[RAW_LITERAL_COST, MAX_LITERAL_COST]` so rare later-span bytes
/// are neither priced artificially cheap nor unboundedly expensive.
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

/// Estimate per-token `(ll_nib << 4) | ml_nib` costs in scaled eighth-bits
/// from observed sequence-token frequencies `freq` (summing to `total`).
///
/// Compares inline PivCo-Huffman (with `inline_overhead_bytes` and per-token
/// `bias`) against raw 8-bit tokens (`RAW_LITERAL_COST`), returning raw costs
/// whenever entropy coding would not save bytes or `total <= inline_overhead_bytes`.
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
