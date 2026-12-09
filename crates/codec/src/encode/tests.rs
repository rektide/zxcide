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
    dense_match::Parser::default().parse(plain, 0, None, &mut matches);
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
    dense_match::Parser::default().parse(b"abcdefgh#fghijkl#abcdefghijkl", 17, None, &mut matches);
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
    parser.parse(&history, 3, None, &mut matches);
    assert_eq!(matches.len(), 1);
    assert_eq!((matches[0].at, matches[0].len, matches[0].off), (0, plain.len(), 2));
    dense_roundtrip(&plain, Some(&dict), 12);

    let dict = dictionary(42, 65535);
    let bytes = &dict.content[..128];
    let plain = [&b"!"[..], bytes].concat();
    let history = [&dict.content[..], &plain].concat();
    parser.parse(&history, dict.content.len(), None, &mut matches);
    assert_eq!(matches.len(), 1);
    assert_eq!(
        (matches[0].at, matches[0].len, matches[0].off),
        (1, bytes.len(), u16::MAX)
    );
    dense_roundtrip(&plain, Some(&dict), 12);

    let beyond_window = [&dict.content[..], b"!?", bytes].concat();
    parser.parse(&beyond_window, dict.content.len(), None, &mut matches);
    assert!(matches.is_empty());
}

#[test]
fn dense_long_match_extends_past_parse_spans_and_roundtrips() {
    let plain = vec![0x42; 1 << 21];
    let mut matches = Vec::new();
    dense_match::Parser::default().parse(&plain, 0, None, &mut matches);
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
