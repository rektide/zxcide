use super::*;

fn dictionary(mut seed: u64, len: usize) -> Dictionary {
    let content = (0..len)
        .map(|_| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed as u8
        })
        .collect();
    // Two distinct objects may have the same ID. Match tables and history
    // prefixes are tied to a dictionary's unique identity, not its frame ID.
    Dictionary::for_test(content)
}

#[test]
fn seed_replays_all_boundary_hashes_and_last_collision_wins() {
    let dict = dictionary(42, 65535);
    let prefix = dict.content.len();
    let mut cached = Vec::new();
    for block in [b"ABC123", b"XYZ987", b"AXZ321"] {
        let mut history = dict.content.clone();
        history.extend_from_slice(block);

        let mut expected = vec![u32::MAX; MATCH_SLOTS];
        for i in 0..prefix {
            expected[key(&history, i)] = i as u32;
        }
        prepare_seed(&history, &dict, &mut cached);
        assert_eq!(cached, expected);
        let seed = dict.match_seed.get().unwrap();
        for i in prefix - 3..prefix {
            assert!((seed[key(&history, i)] as usize) < prefix - 3 || seed[key(&history, i)] == u32::MAX);
        }
        // Emulate block writes between calls, even if every slot was changed.
        cached.fill(1);
    }
}

#[test]
fn seeded_encoder_matches_unseeded_across_dictionary_switches() {
    let a = dictionary(42, 65535);
    let b = dictionary(314, MIN_SEED_DICTIONARY);
    let mut cached = BlockEncoder::default();
    let mut unseeded = BlockEncoder::default();
    let mut byte = 0;
    for mode in [Mode::Split, Mode::Packed, Mode::Dense] {
        for (index, dict, size) in [
            (0, Some(&a), 4096),
            (FIRST_SEEDED_INDEX, Some(&a), 4096),
            (FIRST_SEEDED_INDEX + 1, Some(&a), 4096),
            (FIRST_SEEDED_INDEX + 2, Some(&b), 4096),
            (0, Some(&b), 44),
            (1, None, 63),
            (FIRST_SEEDED_INDEX + 3, Some(&b), 45),
            (0, Some(&a), 4095),
        ] {
            let mut plain = vec![byte; size];
            if let Some(d) = dict {
                let span = size.min(256) / 2;
                plain[1..=span].copy_from_slice(&d.content[500..500 + span]);
            }
            byte += 1;
            let opt = EncodeOptions {
                block_log: 12,
                mode,
                dictionary: dict,
                ..Default::default()
            };
            let expected = unseeded.encode(&plain, EncodeOptions { block_log: 19, ..opt }, index);
            let actual = cached.encode(&plain, opt, index);
            assert_eq!(
                (actual.kind, actual.payload, actual.checksum),
                (expected.kind, expected.payload, expected.checksum)
            );
        }
    }
    assert_eq!(a.match_seed.get().unwrap().len(), MATCH_SLOTS);
    assert_eq!(b.match_seed.get().unwrap().len(), MATCH_SLOTS);
    let a_dense = a.dense_seed.get().unwrap();
    assert_eq!(a_dense.heads.len(), 1 << dense_match::HASH_BITS);
    assert_eq!(a_dense.links.len(), a.content.len() - (dense_match::MIN_MATCH - 1));
    let b_dense = b.dense_seed.get().unwrap();
    assert_eq!(b_dense.heads.len(), 1 << dense_match::HASH_BITS);
    assert_eq!(b_dense.links.len(), b.content.len() - (dense_match::MIN_MATCH - 1));
}

#[test]
fn dense_search_can_use_an_older_longer_match() {
    let plain = b"ABCDE01234!ABCDE9=====ABCDE01234?";
    let at = plain.len() - 11;
    let mut matches = Vec::new();
    dense_match::Parser::default().parse(plain, 0, None, None, crate::DensePricing::Adaptive, &mut matches);
    assert!(
        matches
            .iter()
            .any(|m| (m.at, m.len, usize::from(m.off)) == (at, 10, at - 1))
    );
}

#[test]
fn dense_parse_can_shorten_a_match_to_start_the_next_one() {
    // Match lengths at plaintext positions 0 and 5 are 8 and 7. Taking
    // the full match at 0 would leave four literals rather than a match.
    let mut matches = Vec::new();
    dense_match::Parser::default().parse(
        b"abcdefgh#fghijkl#abcdefghijkl",
        17,
        None,
        None,
        crate::DensePricing::Adaptive,
        &mut matches,
    );
    assert_eq!(
        matches.iter().map(|m| (m.at, m.len)).collect::<Vec<_>>(),
        [(0, 5), (5, 7)]
    );
}

fn dense_roundtrip(plain: &[u8], dict: Option<&Dictionary>, block_log: u8) {
    let mut archive = Vec::new();
    crate::encode(
        plain,
        &mut archive,
        EncodeOptions {
            mode: Mode::Dense,
            dictionary: dict,
            block_log,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(archive[16], 1, "expected a compressed SPL block");
    let mut decoded = Vec::new();
    crate::decode(
        &archive[..],
        &mut decoded,
        crate::DecodeOptions {
            dictionaries: dict.map_or(&[], std::slice::from_ref),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(plain, decoded);
}

#[test]
fn dense_history_includes_dictionary_join_and_exact_window_limit() {
    let mut parser = dense_match::Parser::default();
    let mut matches = Vec::new();
    let mut dict = dictionary(0, 3);
    dict.content.copy_from_slice(b"xyz");
    let plain = dict.content.repeat(64);
    let history = [&dict.content[..], &plain].concat();
    parser.parse(&history, 3, None, None, crate::DensePricing::Adaptive, &mut matches);
    assert_eq!(matches.len(), 1);
    assert_eq!((matches[0].at, matches[0].len, matches[0].off), (0, plain.len(), 2));
    dense_roundtrip(&plain, Some(&dict), 12);

    let dict = dictionary(42, 65535);
    let bytes = &dict.content[..128];
    let plain = [&b"!"[..], bytes].concat();
    let history = [&dict.content[..], &plain].concat();
    parser.parse(
        &history,
        dict.content.len(),
        None,
        None,
        crate::DensePricing::Adaptive,
        &mut matches,
    );
    assert_eq!(matches.len(), 1);
    assert_eq!(
        (matches[0].at, matches[0].len, matches[0].off),
        (1, bytes.len(), u16::MAX)
    );
    dense_roundtrip(&plain, Some(&dict), 12);

    let beyond_window = [&dict.content[..], b"!?", bytes].concat();
    parser.parse(
        &beyond_window,
        dict.content.len(),
        None,
        None,
        crate::DensePricing::Adaptive,
        &mut matches,
    );
    assert!(matches.is_empty());
}

#[test]
fn dense_long_match_extends_past_parse_spans_and_roundtrips() {
    let plain = vec![0x42; 1 << 21];
    let mut matches = Vec::new();
    dense_match::Parser::default().parse(&plain, 0, None, None, crate::DensePricing::Adaptive, &mut matches);
    assert_eq!(matches.len(), 1);
    assert_eq!((matches[0].at, matches[0].len, matches[0].off), (1, plain.len() - 1, 0));
    dense_roundtrip(&plain, None, 21);
}

#[test]
fn dictionary_is_send_sync_and_uids_are_unique() {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<Dictionary>();
    let a = dictionary(1, 64);
    let b = dictionary(1, 64);
    assert_eq!(a.id(), b.id());
    assert_ne!(a.uid, b.uid);
}

#[test]
fn dense_seed_replays_all_boundary_hashes_and_matches_fresh_tables() {
    for len in [3, 4, 5, MIN_SEED_DICTIONARY, 65535] {
        let mut dict = dictionary(99, len);
        // When long enough, copy an interior 5-byte sequence across the join
        // so boundary inserts collide directly with both interior and boundary keys.
        let mut forced_block = b"ABC12345".to_vec();
        if len >= 16 {
            let saved = dict.content[10..15].to_vec();
            dict.content[len - 4..].copy_from_slice(&saved[..4]);
            forced_block[0] = saved[4];
        }
        let prefix = dict.content.len();
        let interior = prefix.saturating_sub(dense_match::MIN_MATCH - 1);
        let repeated = dict.content.repeat(2);
        let mut cached = dense_match::Parser::default();
        for block in [
            &forced_block[..],
            b"XYZ98765",
            b"AXZ32100",
            &repeated[..repeated.len().min(8)],
        ] {
            let mut history = dict.content.clone();
            history.extend_from_slice(block);

            let mut expected = dense_match::Parser::default();
            expected.reset_tables();
            expected.index(&history, 0..prefix);

            cached.prepare_seed(&history, &dict);
            assert_eq!(cached.heads, expected.heads);
            assert_eq!(cached.links[..prefix], expected.links[..prefix]);

            let seed = dict.dense_seed.get().unwrap();
            assert_eq!(seed.links.len(), interior);
            assert!(seed.heads.iter().all(|&h| h == u32::MAX || (h as usize) < interior));
            // Emulate block writes between calls, even if every slot was dirtied.
            cached.heads.fill(1);
            cached.links.fill(0x1234);
        }
    }
}

#[test]
fn repeated_single_frame_calls_warm_seeds_and_match_unseeded() {
    for mode in [Mode::Split, Mode::Packed, Mode::Dense] {
        let dict = dictionary(77, 65535);
        let mut encoder = crate::Encoder::default();
        let opt = EncodeOptions {
            block_log: 12,
            mode,
            dictionary: Some(&dict),
            ..Default::default()
        };
        let is_dense = matches!(mode, Mode::Dense);
        for call in 0..FIRST_SEEDED_INDEX + 4 {
            let mut plain = vec![(call as u8).wrapping_mul(31); 4096];
            let start = (call as usize * 137) % (dict.content.len() - 512);
            plain[16..272].copy_from_slice(&dict.content[start..start + 256]);
            plain[1000..1256].copy_from_slice(&dict.content[dict.content.len() - 256..]);

            let mut archive = Vec::new();
            encoder.encode(&plain[..], &mut archive, opt).unwrap();

            // Stays cold through FIRST_SEEDED_INDEX calls, then warms on the
            // (FIRST_SEEDED_INDEX + 1)-th single-frame call (index == 0).
            let warmed = if is_dense {
                dict.dense_seed.get().is_some()
            } else {
                dict.match_seed.get().is_some()
            };
            assert_eq!(warmed, call >= FIRST_SEEDED_INDEX, "mode={mode:?} call={call}");

            // Compare entire frame byte-for-byte against a fresh cold dictionary.
            let cold = Dictionary::for_test(dict.content.clone());
            let mut expected = Vec::new();
            crate::encode(
                &plain[..],
                &mut expected,
                EncodeOptions {
                    dictionary: Some(&cold),
                    ..opt
                },
            )
            .unwrap();
            assert!(cold.match_seed.get().is_none() && cold.dense_seed.get().is_none());
            assert_eq!(archive, expected, "mode={mode:?} call={call}");

            // Full frame roundtrip check.
            let mut decoded = Vec::new();
            crate::decode(
                &archive[..],
                &mut decoded,
                crate::DecodeOptions {
                    dictionaries: std::slice::from_ref(&dict),
                    ..Default::default()
                },
            )
            .unwrap();
            assert_eq!(decoded, plain);
        }
    }
}

#[test]
fn block_encoder_reuses_history_prefix_and_isolates_zero_id_dictionaries() {
    let a = dictionary(11, 20_000);
    let b = dictionary(22, 20_000);
    assert_eq!(a.id(), 0);
    assert_eq!(b.id(), 0);
    assert_ne!(a.uid, b.uid);

    for mode in [Mode::Split, Mode::Packed, Mode::Dense] {
        let mut reused = BlockEncoder::default();
        let steps: [(Option<&Dictionary>, usize); 7] = [
            (Some(&a), 0),
            (Some(&a), 1),
            (Some(&b), 0),
            (None, 0),
            (Some(&b), 1),
            (Some(&a), 2),
            (Some(&b), 2),
        ];
        for (step, (dict, offset_idx)) in steps.into_iter().enumerate() {
            let mut plain = vec![(step as u8).wrapping_mul(17); 4096];
            if let Some(d) = dict {
                let off = 100 + offset_idx * 500;
                plain[32..288].copy_from_slice(&d.content[off..off + 256]);
            }
            let opt = EncodeOptions {
                block_log: 12,
                mode,
                dictionary: dict,
                ..Default::default()
            };
            let actual = reused.encode(&plain, opt, step as u64);
            let mut fresh = BlockEncoder::default();
            let expected = fresh.encode(&plain, EncodeOptions { block_log: 19, ..opt }, step as u64);
            assert_eq!(
                (actual.kind, actual.payload, actual.checksum),
                (expected.kind, expected.payload, expected.checksum),
                "mode={mode:?} step={step}"
            );
            if let Some(d) = dict {
                assert_eq!(reused.history_dict, Some(d.uid));
                assert_eq!(&reused.history[..d.content.len()], &d.content[..]);
            }
        }
    }
}

#[test]
fn dense_seeded_matches_unseeded_across_block_sizes_and_dict_sizes() {
    for dict_len in [3, 4, 5, MIN_SEED_DICTIONARY - 1, MIN_SEED_DICTIONARY, 65535] {
        let dict = dictionary(500 + dict_len as u64, dict_len);
        let mut cached = BlockEncoder::default();
        let mut unseeded = BlockEncoder::default();
        for block_log in [12u8, 14, 16, 19] {
            let size = (1usize << block_log).min(8192);
            let mut plain = vec![block_log ^ 0x5a; size];
            let span = dict_len.min(256);
            plain[4..4 + span].copy_from_slice(&dict.content[dict_len - span..]);
            if dict_len >= 64 {
                plain[512..576].copy_from_slice(&dict.content[..64]);
            }
            let opt = EncodeOptions {
                block_log,
                mode: Mode::Dense,
                dictionary: Some(&dict),
                ..Default::default()
            };
            for index in [0, FIRST_SEEDED_INDEX, FIRST_SEEDED_INDEX + 1] {
                let actual = cached.encode(&plain, opt, index);
                let expected = unseeded.encode(&plain, EncodeOptions { block_log: 19, ..opt }, index);
                assert_eq!(
                    (actual.kind, actual.payload, actual.checksum),
                    (expected.kind, expected.payload, expected.checksum),
                    "dict_len={dict_len} block_log={block_log} index={index}"
                );
            }
            dense_roundtrip(&plain, Some(&dict), block_log);
        }
        assert_eq!(dict.dense_seed.get().is_some(), dict_len >= MIN_SEED_DICTIONARY);
    }
}

#[cfg(feature = "ledger")]
#[test]
fn history_prefix_copy_ledger_charges_only_on_dict_change() {
    let a = dictionary(101, 20_000);
    let b = dictionary(202, 24_000);
    let mut encoder = BlockEncoder::default();
    let plain = vec![0x33; 4096];
    let opt = |d| EncodeOptions {
        block_log: 12,
        mode: Mode::Split,
        dictionary: d,
        ..Default::default()
    };

    let _ = crate::ledger::take();
    let _ = encoder.encode(&plain, opt(Some(&a)), 0);
    let first = crate::ledger::take();
    assert_eq!(first.get("copy:history prefix"), Some(&(a.content.len() as u64)));

    // Same dictionary: prefix is reused, zero prefix bytes copied.
    let _ = encoder.encode(&plain, opt(Some(&a)), 1);
    let second = crate::ledger::take();
    assert_eq!(second.get("copy:history prefix"), None);

    // Intervening no-dict block does not evict the cached prefix.
    let _ = encoder.encode(&plain, opt(None), 0);
    let _ = crate::ledger::take();
    let _ = encoder.encode(&plain, opt(Some(&a)), 2);
    let after_none = crate::ledger::take();
    assert_eq!(after_none.get("copy:history prefix"), None);

    // Switching to another id==0 dictionary copies the new prefix once.
    let _ = encoder.encode(&plain, opt(Some(&b)), 0);
    let switched = crate::ledger::take();
    assert_eq!(switched.get("copy:history prefix"), Some(&(b.content.len() as u64)));
}

fn zxd_with_tree(content: &[u8], table: &[u8; 128]) -> Dictionary {
    let mut raw = Vec::with_capacity(16 + content.len() + 128);
    let mut h = [0u8; 16];
    h[..4].copy_from_slice(&0x9cb0_d1c7u32.to_le_bytes());
    h[4] = 2;
    h[6..8].copy_from_slice(&(content.len() as u16).to_le_bytes());
    let id = checksum(table, u64::from(checksum(content, 0)));
    h[8..12].copy_from_slice(&id.to_le_bytes());
    let sum = crate::wire::header_sum(&h).to_le_bytes();
    h[14..16].copy_from_slice(&sum);
    raw.extend_from_slice(&h);
    raw.extend_from_slice(content);
    raw.extend_from_slice(table);
    Dictionary::from_bytes(&raw).unwrap()
}

#[test]
fn dense_literal_costs_adapt_to_skew_uniform_and_dictionary_trees() {
    // Exact integer log2 at powers of two, monotonic on 1..=512, and safe at u64::MAX.
    for shift in 0..64u32 {
        assert_eq!(dense_match::log2_q8(1u64 << shift), shift << 8);
    }
    assert_eq!(dense_match::log2_q8(u64::MAX), 64 << 8);
    for x in 1..512u64 {
        assert!(dense_match::log2_q8(x) <= dense_match::log2_q8(x + 1));
    }

    // Empty and small blocks without a dictionary tree price every byte as raw (8 bits).
    assert_eq!(
        dense_match::literal_costs(&[], None),
        [dense_match::RAW_LITERAL_COST; 256]
    );
    assert_eq!(
        dense_match::literal_costs(&[b'a'; 256], None),
        [dense_match::RAW_LITERAL_COST; 256]
    );

    // Uniform high-entropy blocks fall back to raw (8 bits) rather than 11 bits.
    let uniform: Vec<u8> = (0..=255u8).cycle().take(4096).collect();
    assert_eq!(
        dense_match::literal_costs(&uniform, None),
        [dense_match::RAW_LITERAL_COST; 256]
    );

    // Skewed blocks price frequent bytes below raw and rare bytes above raw up to 11 bits.
    let mut skewed = Vec::with_capacity(4096);
    skewed.extend(std::iter::repeat_n(b' ', 2048));
    skewed.extend(std::iter::repeat_n(b'0', 1024));
    skewed.extend(std::iter::repeat_n(b',', 512));
    skewed.extend(std::iter::repeat_n(b':', 511));
    skewed.push(0xff);
    let costs = dense_match::literal_costs(&skewed, None);
    assert_eq!(costs[usize::from(b' ')], dense_match::MIN_LITERAL_COST);
    assert_eq!(costs[usize::from(b'0')], 2 << dense_match::COST_SHIFT);
    assert_eq!(costs[usize::from(b',')], 3 << dense_match::COST_SHIFT);
    assert!(costs[usize::from(b':')] < dense_match::RAW_LITERAL_COST);
    assert_eq!(costs[0xff], dense_match::MAX_LITERAL_COST);

    // Small blocks with a covering shared dictionary tree use its exact code lengths.
    let mut table = [0u8; 128];
    // Canonical 4-symbol tree: ' '=1, 'a'=2, 'b'=3, 'c'=3 (Kraft = 1/2 + 1/4 + 1/8 + 1/8 = 1).
    let set = |t: &mut [u8; 128], sym: u8, len: u8| {
        t[usize::from(sym) / 2] |= len << (4 * (sym % 2));
    };
    set(&mut table, b' ', 1);
    set(&mut table, b'a', 2);
    set(&mut table, b'b', 3);
    set(&mut table, b'c', 3);
    let dict = zxd_with_tree(b"abc abc abc ", &table);
    let dl = dict.tree.as_ref().unwrap().lengths();
    let small_covered = b" a b c  a b c  a b c  a b c ".repeat(4);
    assert!(small_covered.len() <= 256);
    let dict_costs = dense_match::literal_costs(&small_covered, Some(dl));
    assert_eq!(dict_costs[usize::from(b' ')], 1 << dense_match::COST_SHIFT);
    assert_eq!(dict_costs[usize::from(b'a')], 2 << dense_match::COST_SHIFT);
    assert_eq!(dict_costs[usize::from(b'b')], 3 << dense_match::COST_SHIFT);
    assert_eq!(dict_costs[usize::from(b'z')], dense_match::MAX_LITERAL_COST);

    // A flat 8-bit dictionary tree does not beat raw on a small block.
    let flat_table = [0x88u8; 128];
    let flat_dict = zxd_with_tree(b"0123456789abcdef", &flat_table);
    assert_eq!(
        dense_match::literal_costs(&small_covered, Some(flat_dict.tree.as_ref().unwrap().lengths())),
        [dense_match::RAW_LITERAL_COST; 256]
    );

    // An uncovered large skewed block falls back to inline estimates instead of
    // pricing common bytes as missing from the dictionary tree.
    let mut uncovered = Vec::with_capacity(2048);
    uncovered.extend(std::iter::repeat_n(b'x', 1024));
    uncovered.extend(std::iter::repeat_n(b'y', 512));
    uncovered.extend(std::iter::repeat_n(b'z', 512));
    let fallback_costs = dense_match::literal_costs(&uncovered, Some(dl));
    assert_eq!(fallback_costs[usize::from(b'x')], 1 << dense_match::COST_SHIFT);
    assert_eq!(fallback_costs[usize::from(b'y')], 2 << dense_match::COST_SHIFT);
    assert_eq!(fallback_costs[usize::from(b'z')], 2 << dense_match::COST_SHIFT);

    // Worst-case full-span parse cannot overflow u32 path costs.
    assert!(dense_match::SPAN as u64 * u64::from(dense_match::MAX_LITERAL_COST) < u64::from(u32::MAX));
    let mut span_plus = vec![b' '; dense_match::SPAN + 128];
    for (i, b) in span_plus.iter_mut().enumerate().step_by(97) {
        *b = (i as u8).wrapping_mul(37) | 0x80;
    }
    let mut matches = Vec::new();
    dense_match::Parser::default().parse(
        &span_plus,
        0,
        None,
        Some(dl),
        crate::DensePricing::Adaptive,
        &mut matches,
    );
}

#[test]
fn dense_seeded_matches_unseeded_with_dictionary_huffman_tree() {
    // Build a >= MIN_SEED_DICTIONARY dictionary that also carries a shared Huffman tree.
    let mut table = [0u8; 128];
    // 16-symbol tree covering '0'..='7' (3 bits) and 'a'..='h' (5 bits):
    // Kraft = 8 * 2^-3 + ... wait: use 8 symbols at 3 bits? Kraft = 8 * 1/8 = 1!
    // Use 4 symbols at 2 bits? Better: 16 symbols with varying lengths summing to 1:
    // ' ' = 1 (1/2), '0'..='3' = 4 (4/16 = 1/4), 'a'..='h' = 5 (8/32 = 1/4) -> total = 1!
    let set = |t: &mut [u8; 128], sym: u8, len: u8| {
        t[usize::from(sym) / 2] |= len << (4 * (sym % 2));
    };
    set(&mut table, b' ', 1);
    for b in b'0'..=b'3' {
        set(&mut table, b, 4);
    }
    for b in b'a'..=b'h' {
        set(&mut table, b, 5);
    }
    let alphabet = b"    0123abcdefgh";
    let mut seed = 0x1234_5678_9abc_def0u64;
    let content: Vec<u8> = (0..MIN_SEED_DICTIONARY + 256)
        .map(|_| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            alphabet[(seed as usize) % alphabet.len()]
        })
        .collect();
    let dict = zxd_with_tree(&content, &table);
    assert!(dict.tree.is_some());

    let mut cached = BlockEncoder::default();
    let mut unseeded = BlockEncoder::default();
    for (index, len) in [(0, 192), (FIRST_SEEDED_INDEX, 192), (FIRST_SEEDED_INDEX + 1, 2048)] {
        let mut plain: Vec<u8> = (0..len)
            .map(|i| alphabet[(i * 7 + index as usize * 3) % alphabet.len()])
            .collect();
        plain[8..48].copy_from_slice(&content[content.len() - 40..]);
        let opt = EncodeOptions {
            block_log: 12,
            mode: Mode::Dense,
            dictionary: Some(&dict),
            ..Default::default()
        };
        let actual = cached.encode(&plain, opt, index);
        let expected = unseeded.encode(&plain, EncodeOptions { block_log: 19, ..opt }, index);
        assert_eq!(
            (actual.kind, actual.payload, actual.checksum),
            (expected.kind, expected.payload, expected.checksum),
            "index={index} len={len}"
        );
        dense_roundtrip(&plain, Some(&dict), 12);
    }
    assert!(dict.dense_seed.get().is_some());
}

#[test]
fn dense_record_like_data_roundtrips_with_and_without_dictionary() {
    let mut rng = 0x5eed_cafe_1234_5678u64;
    let mut next_u64 = || {
        rng ^= rng << 13;
        rng ^= rng >> 7;
        rng ^= rng << 17;
        rng
    };
    let hex = b"0123456789abcdef";

    let mut json_records = Vec::new();
    let svcs = ["api-gw", "auth-svc", "billing", "catalog"];
    let lvls = ["INFO", "WARN", "DEBUG"];
    for i in 0..400u64 {
        let r = next_u64();
        let mut req = [0u8; 16];
        for (k, slot) in req.iter_mut().enumerate() {
            *slot = hex[((r >> ((k % 16) * 4)) & 0xf) as usize];
        }
        let s = format!(
            "{{\"ts\":{},\"lvl\":\"{}\",\"svc\":\"{}\",\"req\":\"{}\",\"uid\":{:06},\"ms\":{:03},\"ok\":{}}}\n",
            1733770000 + i,
            lvls[(r as usize) % lvls.len()],
            svcs[((r >> 8) as usize) % svcs.len()],
            std::str::from_utf8(&req).unwrap(),
            (r >> 16) % 999_999,
            (r >> 36) % 500,
            if r & 7 == 0 { "false" } else { "true" }
        );
        json_records.extend_from_slice(s.as_bytes());
    }

    let mut mixed_binary = Vec::new();
    for i in 0..800u64 {
        mixed_binary.extend_from_slice(b"REC:");
        mixed_binary.extend_from_slice(&(i as u16).to_le_bytes());
        mixed_binary.extend_from_slice(b":       :");
        for _ in 0..16 {
            mixed_binary.push((next_u64() & 0xff) as u8);
        }
        mixed_binary.extend_from_slice(b":END        \n");
    }

    // Structured JSON records use inline Huffman literals and roundtrip cleanly.
    let mut json_archive = Vec::new();
    crate::encode(
        &json_records[..],
        &mut json_archive,
        EncodeOptions {
            mode: Mode::Dense,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(json_archive[16], 1);
    assert_eq!(json_archive[32], 2, "expected inline Huffman literals on JSON records");
    assert!(json_archive.len() * 4 < json_records.len());
    dense_roundtrip(&json_records, None, 19);
    dense_roundtrip(&mixed_binary, None, 19);
}

#[test]
fn shared_extend_matches_bytewise_comparison() {
    let mut data = Vec::with_capacity(96);
    for i in 0..96u8 {
        data.push(i.wrapping_mul(29).wrapping_add(7));
    }
    for prefix_len in 0..=25usize {
        for dist in [1usize, 3, 5, 8, 16, 24] {
            let mut buf = data[..dist + prefix_len + 12].to_vec();
            for k in 0..prefix_len {
                buf[dist + k] = buf[k];
            }
            // Force a mismatch right after `prefix_len` (when within bounds).
            buf[dist + prefix_len] = buf[prefix_len].wrapping_add(1);
            let got = extend(&buf, dist, 0);
            let expected = buf[dist..].iter().zip(buf.iter()).take_while(|(a, b)| a == b).count();
            assert_eq!(got, expected, "prefix_len={prefix_len} dist={dist}");
        }
    }
    // End-of-slice match (no differing byte before EOF).
    let repeat = b"abcdef0123456789".repeat(3);
    assert_eq!(extend(&repeat, 16, 0), repeat.len() - 16);
    assert_eq!(extend(&repeat, repeat.len() - 3, repeat.len() - 19), 3);
}

fn count_extended_match_tokens(payload: &[u8]) -> (usize, usize) {
    let n = u32::from_le_bytes(payload[0..4].try_into().unwrap()) as usize;
    let nl = u32::from_le_bytes(payload[4..8].try_into().unwrap()) as usize;
    let le = payload[8];
    let te = payload[9];
    let mut pos = 12;
    let lit_size = if le == 0 {
        nl
    } else {
        let s = u32::from_le_bytes(payload[pos..pos + 4].try_into().unwrap()) as usize;
        pos += 4;
        s
    };
    let seq_size = if te == 0 {
        n
    } else {
        let s = u32::from_le_bytes(payload[pos..pos + 4].try_into().unwrap()) as usize;
        pos += 4;
        s
    };
    pos += lit_size;
    let seq_data = &payload[pos..pos + seq_size];
    let tokens = match te {
        0 => seq_data.to_vec(),
        2 => {
            let tree = crate::entropy::Tree::new(&seq_data[..128]).unwrap();
            let mut out = Vec::new();
            let mut merge = Vec::new();
            tree.decode_into(&seq_data[128..], n, &mut out, &mut merge)
                .unwrap()
                .to_vec()
        }
        other => panic!("unexpected token encoding {other}"),
    };
    let extended = tokens.iter().filter(|&&t| (t & 15) == 15).count();
    (n, extended)
}

#[test]
fn split_plan_boundary_lengths_overlaps_and_piece_caps() {
    // Non-overlapping distances: verify exact boundaries for both Split (4 pieces, <= 76)
    // and Dense (2 pieces, <= 38) caps.
    for max_pieces in [MAX_DENSE_SPLIT_PIECES, MAX_SPLIT_PIECES] {
        let max_len = max_pieces * INLINE_MATCH_MAX;
        assert!(
            split_plan(
                Match {
                    at: 64,
                    len: INLINE_MATCH_MAX,
                    off: 63
                },
                max_pieces
            )
            .is_none()
        );
        for len in [20usize, 21, 24, 38, 39, 57, 58, 76, 77, 100, 500] {
            let m = Match { at: 64, len, off: 63 };
            if len <= max_len {
                let (cap, pieces) = split_plan(m, max_pieces).expect("expected split plan within cap");
                assert_eq!(cap, INLINE_MATCH_MAX);
                assert!(pieces <= max_pieces, "len={len} pieces={pieces} max={max_pieces}");
                let mut out = Vec::new();
                push_split_match(&mut out, m, cap, pieces);
                assert_eq!(out.len(), pieces);
                let mut cursor = m.at;
                for piece in &out {
                    assert_eq!(piece.at, cursor);
                    assert_eq!(piece.off, m.off);
                    assert!((5..=19).contains(&piece.len), "len={len} piece={}", piece.len);
                    cursor += piece.len;
                }
                assert_eq!(cursor, m.at + m.len);
            } else {
                assert!(
                    split_plan(m, max_pieces).is_none(),
                    "len={len} must stay unsplit above max_pieces={max_pieces} (max_len={max_len})"
                );
            }
        }
    }

    // Overlapping dist 1..=4 must never be split (cannot hit Spl16::batch).
    for dist in 1usize..=4 {
        for len in [20usize, 24, 38, 100] {
            let m = Match {
                at: 64,
                len,
                off: (dist - 1) as u16,
            };
            assert!(split_plan(m, MAX_SPLIT_PIECES).is_none(), "dist={dist} len={len}");
            assert!(split_plan(m, MAX_DENSE_SPLIT_PIECES).is_none(), "dist={dist} len={len}");
        }
    }

    // Small-distance matches must not explode past the piece cap (e.g. dist=6, len=60
    // would need 10 pieces and stays unsplit).
    assert!(
        split_plan(
            Match {
                at: 64,
                len: 60,
                off: 5
            },
            MAX_SPLIT_PIECES
        )
        .is_none(),
        "small-distance match dist=6 len=60 must not split into 10 pieces"
    );
    assert_eq!(
        split_plan(
            Match {
                at: 64,
                len: 24,
                off: 5
            },
            MAX_SPLIT_PIECES
        ),
        Some((6, 4))
    );
    assert!(
        split_plan(
            Match {
                at: 64,
                len: 24,
                off: 5
            },
            MAX_DENSE_SPLIT_PIECES
        )
        .is_none(),
        "dist=6 len=24 needs 4 pieces > MAX_DENSE_SPLIT_PIECES"
    );

    // Overlapping dist 5..=18: every emitted piece satisfies 5 <= piece.len <= dist
    // and pieces <= max_pieces; unrepresentable or over-cap lengths stay unsplit.
    for max_pieces in [MAX_DENSE_SPLIT_PIECES, MAX_SPLIT_PIECES] {
        for dist in 5usize..=18 {
            for len in 20usize..=100 {
                let m = Match {
                    at: 64,
                    len,
                    off: (dist - 1) as u16,
                };
                let needed = len.div_ceil(dist);
                if let Some((cap, pieces)) = split_plan(m, max_pieces) {
                    assert_eq!(cap, dist);
                    assert!(pieces <= max_pieces, "dist={dist} len={len} pieces={pieces}");
                    let mut out = Vec::new();
                    push_split_match(&mut out, m, cap, pieces);
                    assert_eq!(out.len(), pieces);
                    let mut cursor = m.at;
                    for piece in &out {
                        assert_eq!(piece.at, cursor);
                        assert_eq!(piece.off, m.off);
                        assert!(
                            (5..=dist).contains(&piece.len),
                            "dist={dist} len={len} piece={}",
                            piece.len
                        );
                        cursor += piece.len;
                    }
                    assert_eq!(cursor, m.at + m.len);
                } else {
                    assert!(
                        needed > max_pieces || (dist == 5 && len % 5 != 0),
                        "unexpected None for dist={dist} len={len} max_pieces={max_pieces}"
                    );
                }
            }
        }
    }

    // End-to-end encode/decode for repeating patterns with periods 1..=25.
    for period in 1usize..=25 {
        let unit: Vec<u8> = (0..period).map(|i| b'A' + (i as u8 % 26)).collect();
        let mut plain = b"HEADER_PREFIX_0123456789:".to_vec();
        while plain.len() < 2048 {
            plain.extend_from_slice(&unit);
        }
        for mode in [Mode::Split, Mode::Dense] {
            let mut archive = Vec::new();
            crate::encode(
                &plain[..],
                &mut archive,
                EncodeOptions {
                    block_log: 12,
                    mode,
                    favor_decode_speed: Some(100),
                    ..Default::default()
                },
            )
            .unwrap();
            let mut decoded = Vec::new();
            crate::decode(&archive[..], &mut decoded, Default::default()).unwrap();
            assert_eq!(decoded, plain, "period={period} mode={mode:?}");
        }
    }
}

#[test]
fn favor_decode_speed_leaves_over_cap_matches_unsplit_even_at_100_percent() {
    // Build incompressible noise followed by a single long non-overlapping match
    // of length 120 (needs 7 inline pieces > MAX_SPLIT_PIECES) and a second sample
    // with a 50-byte match (needs 3 pieces: splits in Split, stays unsplit in Dense).
    let make_single_match = |match_len: usize| {
        let mut buf = Vec::with_capacity(2048);
        let mut seed = 0xfeed_face_cafe_beefu64 ^ (match_len as u64);
        for _ in 0..1600 {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            buf.push(seed as u8);
        }
        let slice = buf[100..100 + match_len].to_vec();
        buf.extend_from_slice(&slice);
        buf
    };

    let mut enc = BlockEncoder::default();

    // 120-byte match exceeds both Split (4) and Dense (2) piece caps -> byte-identical even at 100%.
    let over_both = make_single_match(120);
    for mode in [Mode::Split, Mode::Dense] {
        let base_opt = EncodeOptions {
            block_log: 16,
            mode,
            favor_decode_speed: None,
            ..Default::default()
        };
        let base = enc.encode(&over_both, base_opt, 0).payload.to_vec();
        let (_, base_ext) = count_extended_match_tokens(&base);
        assert!(base_ext > 0, "expected extended match for mode={mode:?}");
        let fds = enc
            .encode(
                &over_both,
                EncodeOptions {
                    favor_decode_speed: Some(100),
                    ..base_opt
                },
                0,
            )
            .payload
            .to_vec();
        assert_eq!(
            fds, base,
            "120-byte match must stay unsplit at fds=100% in mode={mode:?}"
        );
    }

    // 50-byte repeated matches (3 pieces): split in Mode::Split (<= 4), stay unsplit in Mode::Dense (> 2).
    let mut mid = Vec::new();
    let seg50 = b"0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMN";
    assert_eq!(seg50.len(), 50);
    for i in 0..80usize {
        mid.extend_from_slice(format!("{i:04}:").as_bytes());
        mid.extend_from_slice(seg50);
    }
    let split_base = enc
        .encode(
            &mid,
            EncodeOptions {
                block_log: 16,
                mode: Mode::Split,
                favor_decode_speed: None,
                ..Default::default()
            },
            0,
        )
        .payload
        .to_vec();
    let split_fds = enc
        .encode(
            &mid,
            EncodeOptions {
                block_log: 16,
                mode: Mode::Split,
                favor_decode_speed: Some(100),
                ..Default::default()
            },
            0,
        )
        .payload
        .to_vec();
    let (_, split_base_ext) = count_extended_match_tokens(&split_base);
    let (_, split_fds_ext) = count_extended_match_tokens(&split_fds);
    assert!(
        split_fds_ext < split_base_ext,
        "50-byte matches should split in Mode::Split: base={split_base_ext} fds={split_fds_ext}"
    );

    let dense_base = enc
        .encode(
            &mid,
            EncodeOptions {
                block_log: 16,
                mode: Mode::Dense,
                favor_decode_speed: None,
                ..Default::default()
            },
            0,
        )
        .payload
        .to_vec();
    let dense_fds = enc
        .encode(
            &mid,
            EncodeOptions {
                block_log: 16,
                mode: Mode::Dense,
                favor_decode_speed: Some(100),
                ..Default::default()
            },
            0,
        )
        .payload
        .to_vec();
    assert_eq!(
        dense_fds, dense_base,
        "50-byte matches (3 pieces) must stay unsplit in Mode::Dense at fds=100%"
    );
}

#[test]
fn favor_decode_speed_enforces_budget_and_reduces_extended_matches() {
    // Build compressible data rich in 24..=36 byte non-overlapping matches (within
    // both Split and Dense piece caps) plus longer matches above the cap.
    let mut plain = Vec::new();
    let templates = [
        b"\"svc\":\"payments-gw\",\"ok\":true\n".as_slice(),
        b"\"svc\":\"identity-bk\",\"ok\":true\n".as_slice(),
        b"\"svc\":\"catalog-idx\",\"ok\":false\n".as_slice(),
        b"\"svc\":\"checkout-wk\",\"ok\":true\n".as_slice(),
    ];
    for i in 0..400usize {
        plain.extend_from_slice(format!("{i:04}:").as_bytes());
        plain.extend_from_slice(templates[i % templates.len()]);
    }

    // Also test a tighter, near-incompressible block with two 32-byte matches
    // where budget is small and plain.len() - 1 cap matters.
    let mut tight = Vec::with_capacity(2048);
    let mut seed = 0xfeed_face_cafe_beefu64;
    for _ in 0..1900 {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        tight.push(seed as u8);
    }
    let slice_a = tight[100..132].to_vec();
    let slice_b = tight[400..432].to_vec();
    tight.extend_from_slice(&slice_a);
    tight.push(0xaa);
    tight.extend_from_slice(&slice_b);

    let mut enc = BlockEncoder::default();
    for mode in [Mode::Split, Mode::Dense] {
        for sample in [&plain[..], &tight[..]] {
            let base_opt = EncodeOptions {
                block_log: 16,
                mode,
                favor_decode_speed: None,
                ..Default::default()
            };
            let base = enc.encode(sample, base_opt, 0);
            assert_eq!(base.kind, 1, "expected compressed SPL block for mode={mode:?}");
            let orig_len = base.payload.len();
            let (_, base_ext) = count_extended_match_tokens(base.payload);
            assert!(base_ext > 0, "expected extended matches in baseline for mode={mode:?}");

            for pct in [1u8, 25, 100] {
                let opt = EncodeOptions {
                    favor_decode_speed: Some(pct),
                    ..base_opt
                };
                let split = enc.encode(sample, opt, 0);
                assert_eq!(split.kind, 1, "must never fall back to RAW when baseline compressed");
                let max_len =
                    ((orig_len as u64 * (100 + u64::from(pct))) / 100).min((sample.len() - 1) as u64) as usize;
                assert!(
                    split.payload.len() <= max_len,
                    "mode={mode:?} pct={pct} got {} > max {max_len} (orig={orig_len}, plain={})",
                    split.payload.len(),
                    sample.len()
                );
                assert!(split.payload.len() < sample.len());

                if sample.len() == plain.len() && pct >= 25 {
                    let (_, split_ext) = count_extended_match_tokens(split.payload);
                    assert!(
                        split_ext < base_ext,
                        "expected fewer extended matches for mode={mode:?} pct={pct}: split={split_ext} base={base_ext}"
                    );
                }

                // Full frame roundtrip.
                let mut archive = Vec::new();
                crate::encode(sample, &mut archive, opt).unwrap();
                let mut decoded = Vec::new();
                crate::decode(&archive[..], &mut decoded, Default::default()).unwrap();
                assert_eq!(decoded, sample, "mode={mode:?} pct={pct}");
            }
        }
    }

    // Mode::Packed ignores favor_decode_speed and stays byte-identical.
    let mut packed_base = Vec::new();
    let mut packed_favor = Vec::new();
    crate::encode(
        &plain[..],
        &mut packed_base,
        EncodeOptions {
            block_log: 16,
            mode: Mode::Packed,
            favor_decode_speed: None,
            ..Default::default()
        },
    )
    .unwrap();
    crate::encode(
        &plain[..],
        &mut packed_favor,
        EncodeOptions {
            block_log: 16,
            mode: Mode::Packed,
            favor_decode_speed: Some(100),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(packed_base, packed_favor);
}

#[test]
fn favor_decode_speed_rejects_out_of_range_values() {
    for bad_pct in [0u8, 101, 255] {
        let opt = EncodeOptions {
            favor_decode_speed: Some(bad_pct),
            ..Default::default()
        };
        let mut out = Vec::new();
        let err = crate::encode(&b"hello"[..], &mut out, opt).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);

        let mut sizes = Vec::new();
        let err = crate::stream::EncodeFrame::start(&mut out, opt, &mut sizes)
            .err()
            .expect("expected error");
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
    }
}

#[test]
fn dense_pricing_variants_roundtrip_determinism_and_mode_isolation() {
    use crate::DensePricing;

    // Synthetic multi-span inputs (> 32 KiB) covering text, structured records, and mixed binary.
    let mut text = Vec::with_capacity(48 * 1024);
    let sentences = [
        b"The quick brown fox jumps over the lazy dog in the quiet morning light. ".as_slice(),
        b"All happy families are alike; each unhappy family is unhappy in its own way. ".as_slice(),
        b"It was the best of times, it was the worst of times, it was the age of wisdom. ".as_slice(),
    ];
    for i in 0..640usize {
        text.extend_from_slice(sentences[i % sentences.len()]);
        if i % 5 == 0 {
            text.extend_from_slice(format!("[{i:04}] ").as_bytes());
        }
    }

    let mut records = Vec::with_capacity(48 * 1024);
    let mut rng = 0xfeed_face_9876_5432u64;
    let mut next = || {
        rng ^= rng << 13;
        rng ^= rng >> 7;
        rng ^= rng << 17;
        rng
    };
    let svcs = ["api-gw", "auth-svc", "billing", "catalog"];
    for i in 0..500u64 {
        let r = next();
        records.extend_from_slice(
            format!(
                "{{\"id\":{i:05},\"svc\":\"{}\",\"req\":\"{:016x}\",\"ms\":{:03},\"ok\":{}}}\n",
                svcs[(r as usize) % svcs.len()],
                r,
                (r >> 16) % 500,
                if r & 7 == 0 { "false" } else { "true" }
            )
            .as_bytes(),
        );
    }

    let mut binary = Vec::with_capacity(40 * 1024);
    for i in 0..1024u32 {
        binary.extend_from_slice(b"HDR\0");
        binary.extend_from_slice(&i.to_le_bytes());
        for _ in 0..24 {
            binary.push((next() & 0xff) as u8);
        }
        binary.extend_from_slice(&[0u8; 8]);
    }

    // Dictionary with shared Huffman tree covering the record alphabet.
    let mut table = [0u8; 128];
    let set = |t: &mut [u8; 128], sym: u8, len: u8| {
        t[usize::from(sym) / 2] |= len << (4 * (sym % 2));
    };
    set(&mut table, b' ', 1);
    for b in b'0'..=b'3' {
        set(&mut table, b, 4);
    }
    for b in b'a'..=b'h' {
        set(&mut table, b, 5);
    }
    let alphabet = b"    0123abcdefgh";
    let dict_content: Vec<u8> = (0..MIN_SEED_DICTIONARY + 512)
        .map(|_| alphabet[(next() as usize) % alphabet.len()])
        .collect();
    let dict_with_tree = zxd_with_tree(&dict_content, &table);
    let dict_plain = dictionary(31415, MIN_SEED_DICTIONARY + 256);

    let dict_input: Vec<u8> = (0..40_000)
        .map(|i| alphabet[(i * 7 + (i / 13)) % alphabet.len()])
        .collect();

    let all_pricing = [DensePricing::Flat, DensePricing::Adaptive, DensePricing::AdaptiveTokens];

    for (label, sample, dict) in [
        ("text", &text[..], None),
        ("records", &records[..], None),
        ("binary", &binary[..], None),
        ("dict_plain", &records[..], Some(&dict_plain)),
        ("dict_tree", &dict_input[..], Some(&dict_with_tree)),
    ] {
        for pricing in all_pricing {
            let opt = EncodeOptions {
                mode: Mode::Dense,
                dense_pricing: pricing,
                dictionary: dict,
                ..Default::default()
            };
            let mut first = Vec::new();
            let mut second = Vec::new();
            let mut enc = crate::Encoder::default();
            enc.encode(sample, &mut first, opt).unwrap();
            enc.encode(sample, &mut second, opt).unwrap();
            assert_eq!(first, second, "non-deterministic for {label} {pricing:?}");

            let mut decoded = Vec::new();
            crate::decode(
                &first[..],
                &mut decoded,
                crate::DecodeOptions {
                    dictionaries: dict.map_or(&[], std::slice::from_ref),
                    ..Default::default()
                },
            )
            .unwrap();
            assert_eq!(decoded, sample, "roundtrip mismatch for {label} {pricing:?}");
        }
    }

    // Mode::Split and Mode::Packed must ignore dense_pricing completely.
    for mode in [Mode::Split, Mode::Packed] {
        let mut baseline = Vec::new();
        crate::encode(
            &records[..],
            &mut baseline,
            EncodeOptions {
                mode,
                dense_pricing: DensePricing::Flat,
                ..Default::default()
            },
        )
        .unwrap();
        for pricing in [DensePricing::Adaptive, DensePricing::AdaptiveTokens] {
            let mut other = Vec::new();
            crate::encode(
                &records[..],
                &mut other,
                EncodeOptions {
                    mode,
                    dense_pricing: pricing,
                    ..Default::default()
                },
            )
            .unwrap();
            assert_eq!(other, baseline, "dense_pricing affected {mode:?} ({pricing:?})");
        }
    }
}

#[test]
fn dense_pricing_seeded_matches_unseeded_for_all_variants() {
    use crate::DensePricing;

    let mut table = [0u8; 128];
    let set = |t: &mut [u8; 128], sym: u8, len: u8| {
        t[usize::from(sym) / 2] |= len << (4 * (sym % 2));
    };
    set(&mut table, b' ', 1);
    for b in b'0'..=b'3' {
        set(&mut table, b, 4);
    }
    for b in b'a'..=b'h' {
        set(&mut table, b, 5);
    }
    let alphabet = b"    0123abcdefgh";
    let mut seed = 0xabcd_ef01_2345_6789u64;
    let content: Vec<u8> = (0..MIN_SEED_DICTIONARY + 512)
        .map(|_| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            alphabet[(seed as usize) % alphabet.len()]
        })
        .collect();

    for pricing in [DensePricing::Flat, DensePricing::Adaptive, DensePricing::AdaptiveTokens] {
        let dict = zxd_with_tree(&content, &table);
        let mut cached = BlockEncoder::default();
        let mut unseeded = BlockEncoder::default();
        for (index, len) in [(0, 2048), (FIRST_SEEDED_INDEX, 4096), (FIRST_SEEDED_INDEX + 1, 8192)] {
            let mut plain: Vec<u8> = (0..len)
                .map(|i| alphabet[(i * 11 + index as usize * 5) % alphabet.len()])
                .collect();
            plain[16..80].copy_from_slice(&content[content.len() - 64..]);
            let opt = EncodeOptions {
                block_log: 14,
                mode: Mode::Dense,
                dense_pricing: pricing,
                dictionary: Some(&dict),
                ..Default::default()
            };
            let actual = cached.encode(&plain, opt, index);
            let expected = unseeded.encode(&plain, EncodeOptions { block_log: 19, ..opt }, index);
            assert_eq!(
                (actual.kind, actual.payload, actual.checksum),
                (expected.kind, expected.payload, expected.checksum),
                "pricing={pricing:?} index={index} len={len}"
            );
        }
        assert!(dict.dense_seed.get().is_some(), "expected seed for {pricing:?}");
    }
}

#[test]
fn dense_token_cost_estimator_handles_empty_raw_skewed_and_unseen() {
    // Empty frequency table falls back to initial token cost.
    let empty = [0usize; 256];
    let init = dense_match::token_costs_from_freq(&empty, 0, 132, 4);
    assert!(init.iter().all(|&c| c == 5 << dense_match::COST_SHIFT));

    // Too few tokens for inline Huffman fall back to raw 8 bits.
    let mut small = [0usize; 256];
    small[0] = 100;
    assert_eq!(
        dense_match::token_costs_from_freq(&small, 100, 132, 4),
        [dense_match::RAW_LITERAL_COST; 256]
    );

    // Uniform tokens across all 256 values fall back to raw 8 bits.
    let uniform = [16usize; 256];
    assert_eq!(
        dense_match::token_costs_from_freq(&uniform, 16 * 256, 132, 4),
        [dense_match::RAW_LITERAL_COST; 256]
    );

    // Skewed token frequencies price common tokens below raw and unseen tokens at least raw (up to 11 bits).
    let mut skewed = [0usize; 256];
    skewed[0x00] = 2048;
    skewed[0x10] = 1024;
    skewed[0x21] = 512;
    skewed[0xff] = 1;
    let costs = dense_match::token_costs_from_freq(&skewed, 3585, 132, 4);
    assert!(costs[0x00] < costs[0x10]);
    assert!(costs[0x10] < costs[0x21]);
    assert!(costs[0x21] < dense_match::RAW_LITERAL_COST);
    assert_eq!(costs[0xff], dense_match::MAX_LITERAL_COST);
    // Unseen token must not be priced cheaper than raw or rare seen tokens.
    assert!(costs[0x77] >= dense_match::RAW_LITERAL_COST);
    assert!(costs[0x77] <= dense_match::MAX_LITERAL_COST);
    assert_eq!(costs[0x77], dense_match::MAX_LITERAL_COST);
}
