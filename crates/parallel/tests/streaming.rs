use std::{
    fs,
    io::{self, Read, Write},
    path::Path,
    rc::Rc,
};
use zxcide::{
    DecodeOptions, Dictionary, EncodeOptions, Mode,
    wire::{BLOCK_HEADER_SIZE, DataBlockHeader, FRAME_HEADER_SIZE, FrameHeader},
};
use zxcide_parallel::{Backend, Config, decode, encode};

const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../tests/conformance/v9");
const BLOCK: usize = 4096;

fn config(backend: Backend, workers: usize, slots: usize) -> Config {
    Config {
        workers,
        slots,
        backend,
    }
}

fn fixtures(name: &str) -> Vec<u8> {
    fs::read(Path::new(FIXTURES).join("valid").join(name)).unwrap()
}

fn dictionaries() -> [Dictionary; 3] {
    ["dict_http.zxd", "dict_text.zxd", "dict_id_zero.zxd"].map(|name| Dictionary::from_bytes(&fixtures(name)).unwrap())
}

fn serial(plain: &[u8], options: EncodeOptions<'_>) -> Vec<u8> {
    let mut archive = Vec::new();
    zxcide::encode(plain, &mut archive, options).unwrap();
    archive
}

fn source() -> Vec<u8> {
    let text = fixtures("dict_seekable_l7.expected");
    let mut seed = 0xf12345ad4b67b89e_u64;
    (0..BLOCK * 65 + 37)
        .map(|i| {
            // Mix high-entropy RAW candidates and dictionary-friendly blocks.
            if (i / BLOCK).is_multiple_of(7) {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                seed as u8
            } else {
                text[i % text.len()]
            }
        })
        .collect()
}

#[test]
fn byte_identical_to_serial_for_all_frame_settings() {
    let plain = source();
    let dictionaries = dictionaries();
    for mode in [Mode::Split, Mode::Packed, Mode::Dense] {
        for checksum in [false, true] {
            for seekable in [false, true] {
                for dictionary in [None, Some(&dictionaries[1]), Some(&dictionaries[2])] {
                    let options = EncodeOptions {
                        block_log: 12,
                        mode,
                        checksum,
                        seekable,
                        dictionary,
                        ..Default::default()
                    };
                    let expected = serial(&plain, options);
                    for &backend in Backend::available() {
                        let mut archive = Vec::new();
                        encode(&plain[..], &mut archive, options, config(backend, 3, 5)).unwrap();
                        assert!(archive == expected, "{backend:?}, {options:?}");
                        let mut output = Vec::new();
                        decode(
                            &archive[..],
                            &mut output,
                            DecodeOptions {
                                dictionaries: &dictionaries,
                                max_output: Some(plain.len() as u64),
                            },
                            config(backend, 5, 3),
                        )
                        .unwrap();
                        assert!(output == plain, "{backend:?}, {options:?}");
                    }
                }
            }
        }
    }
}

#[test]
fn matches_reference_vectors_and_serial_rejections() {
    let root = Path::new(FIXTURES);
    let dictionaries = dictionaries();
    let options = DecodeOptions {
        dictionaries: &dictionaries,
        max_output: Some(1 << 21),
    };
    for dir in ["valid", "invalid"] {
        for file in fs::read_dir(root.join(dir)).unwrap() {
            let path = file.unwrap().path();
            if !path.extension().is_some_and(|e| e == "zxc") {
                continue;
            }
            let archive = fs::read(&path).unwrap();
            let mut expected = Vec::new();
            let status = if dir == "valid" {
                expected = fs::read(path.with_extension("expected")).unwrap();
                Ok(())
            } else {
                zxcide::decode(&archive[..], &mut expected, options).map_err(|e| (e.kind(), e.to_string()))
            };
            for &backend in Backend::available() {
                let mut output = Vec::new();
                let result = decode(&archive[..], &mut output, options, config(backend, 3, 4));
                assert_eq!(
                    result.map_err(|e| (e.kind(), e.to_string())),
                    status,
                    "{backend:?} {path:?}"
                );
                assert!(output == expected, "{backend:?} {path:?}");
            }
        }
    }
}

#[test]
fn frame_boundaries_dictionary_changes_and_cumulative_limit() {
    let dictionaries = dictionaries();
    let names = ["dict_seekable_l7", "multiblock_checksum", "empty", "dict_id_zero"];
    let frames = names.map(|name| fixtures(&format!("{name}.zxc")));
    let outputs = names.map(|name| fixtures(&format!("{name}.expected")));
    let archive = frames.concat();
    let expected = outputs.concat();
    for &backend in Backend::available() {
        for (workers, slots) in [(1, 3), (2, 1), (3, 2), (4, 7)] {
            for limit in [expected.len(), expected.len() - 1] {
                let mut output = Vec::new();
                let result = decode(
                    &archive[..],
                    &mut output,
                    DecodeOptions {
                        dictionaries: &dictionaries,
                        max_output: Some(limit as u64),
                    },
                    config(backend, workers, slots),
                );
                if limit == expected.len() {
                    result.unwrap();
                    assert_eq!(output, expected);
                } else {
                    assert_eq!(result.unwrap_err().to_string(), "decoded output limit exceeded");
                    assert_eq!(output, outputs[..3].concat());
                }
            }
        }
    }
}

#[test]
fn compatible_frames_reset_integrity_and_dictionary_on_non_send_io() {
    let dicts = dictionaries();
    let text = fixtures("dict_seekable_l7.expected");
    let plain = source();
    let mut archive = Vec::new();
    let mut expected = Vec::new();
    let mut boundary = 0;
    for (i, (dict, bytes)) in [
        (Some(&dicts[0]), &text[..]),
        (None, &plain[..BLOCK * 2]),
        (Some(&dicts[1]), &text[..]),
        (Some(&dicts[2]), &plain[..BLOCK * 2 + 17]),
    ]
    .into_iter()
    .enumerate()
    {
        let opts = EncodeOptions {
            block_log: 12,
            checksum: i != 1,
            seekable: i % 2 == 0,
            dictionary: dict,
            ..Default::default()
        };
        for _ in 0..5 {
            zxcide::encode(&[][..], &mut archive, opts).unwrap();
        }
        zxcide::encode(bytes, &mut archive, opts).unwrap();
        if i == 3 {
            boundary = expected.len();
        }
        expected.extend_from_slice(bytes);
    }
    for slots in [1, 2, 7] {
        for (limit, written) in [
            (boundary, boundary),
            (boundary + BLOCK - 1, boundary),
            (expected.len(), expected.len()),
        ] {
            let mut output = ShortWriter(Rc::new(()), Vec::new());
            let result = decode(
                Fragmented(&archive, Rc::new(()), false),
                &mut output,
                DecodeOptions {
                    dictionaries: &dicts,
                    max_output: Some(limit as u64),
                },
                config(Backend::Crossbeam, 4, slots),
            );
            if written == expected.len() {
                result.unwrap();
            } else {
                assert_eq!(result.unwrap_err().to_string(), "decoded output limit exceeded");
            }
            assert_eq!(output.1, expected[..written]);
        }
    }
}

#[test]
fn warm_pool_still_resolves_dictionary_for_empty_frames() {
    let dicts = dictionaries();
    let opts = EncodeOptions {
        block_log: 12,
        ..Default::default()
    };
    let prefix = serial(b"verified", opts);
    let empty = serial(
        &[],
        EncodeOptions {
            dictionary: Some(&dicts[2]),
            ..opts
        },
    );
    let archive = [prefix.as_slice(), &empty, &prefix].concat();
    for dictionaries in [&[][..], &dicts[..2]] {
        let mut output = Vec::new();
        let err = decode(
            &archive[..],
            &mut output,
            DecodeOptions {
                dictionaries,
                ..Default::default()
            },
            config(Backend::Crossbeam, 3, 2),
        )
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert_eq!(err.to_string(), "dictionary 00000000 required");
        assert_eq!(output, b"verified");
    }
}

#[test]
fn warm_pool_does_not_cross_malformed_frame_boundaries() {
    let plain = vec![b'x'; BLOCK * 2];
    let options = EncodeOptions {
        block_log: 12,
        seekable: true,
        ..Default::default()
    };
    let warm = serial(b"first frame", options);
    let frame = serial(&plain, options);
    let settings = FrameHeader::parse(frame[..FRAME_HEADER_SIZE].try_into().unwrap()).unwrap();
    let mut eof = FRAME_HEADER_SIZE;
    for _ in 0..2 {
        eof += DataBlockHeader::parse(frame[eof..eof + BLOCK_HEADER_SIZE].try_into().unwrap(), settings)
            .unwrap()
            .disk_size();
    }
    for (offset, message) in [
        (eof - 1, "block checksum mismatch"),
        (eof + BLOCK_HEADER_SIZE - 1, "invalid EOF block header"),
        (eof + 2 * BLOCK_HEADER_SIZE - 1, "invalid seek table header"),
        (frame.len() - 1, "frame footer or digest mismatch"),
    ] {
        let mut bad = frame.clone();
        bad[offset] ^= 1;
        let bytes = [warm.as_slice(), &bad, &warm].concat();
        let mut input = bytes.as_slice();
        let mut expected = Vec::new();
        let err = zxcide::decode(&mut input, &mut expected, Default::default()).unwrap_err();
        assert_eq!(err.to_string(), message);
        let mut output = Vec::new();
        let mut parallel_input = bytes.as_slice();
        let err = decode(
            &mut parallel_input,
            &mut output,
            Default::default(),
            config(Backend::Crossbeam, 4, 3),
        )
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert_eq!(err.to_string(), message);
        assert_eq!(output, expected);
        assert!(parallel_input.ends_with(&warm));
    }
}

#[test]
fn corruption_and_read_failure_report_in_order() {
    let plain = source();
    let options = EncodeOptions {
        block_log: 12,
        ..EncodeOptions::default()
    };
    let mut archive = serial(&plain[..BLOCK * 4], options);
    let settings = FrameHeader::parse(archive[..FRAME_HEADER_SIZE].try_into().unwrap()).unwrap();
    let mut p = FRAME_HEADER_SIZE;
    let starts = std::array::from_fn::<_, 4, _>(|_| {
        let start = p;
        p += DataBlockHeader::parse(archive[p..p + BLOCK_HEADER_SIZE].try_into().unwrap(), settings)
            .unwrap()
            .disk_size();
        start
    });
    // Block 1 fails in a worker. Block 3 fails synchronously during admission
    // (invalid header). Either may be noticed first, but block 1 must win.
    archive[starts[2] - 1] ^= 1;
    archive[starts[3] + 7] ^= 1;
    for &backend in Backend::available() {
        for (input, kind, reason) in [
            (
                &archive[..],
                io::ErrorKind::InvalidData,
                Some("block checksum mismatch"),
            ),
            (&archive[..starts[1] + 1], io::ErrorKind::UnexpectedEof, None),
        ] {
            let mut output = Vec::new();
            let error = decode(input, &mut output, DecodeOptions::default(), config(backend, 3, 5)).unwrap_err();
            assert_eq!(error.kind(), kind);
            if let Some(reason) = reason {
                assert_eq!(error.to_string(), reason);
            }
            assert_eq!(output, plain[..BLOCK]);
        }
    }
}

struct Fragmented<'a>(&'a [u8], Rc<()>, bool);
impl Read for Fragmented<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.2 = !self.2;
        if self.2 {
            return Err(io::ErrorKind::Interrupted.into());
        }
        let n = buf.len().min(Rc::strong_count(&self.1) + 23);
        self.0.read(&mut buf[..n])
    }
}

struct ShortWriter(Rc<()>, Vec<u8>);
impl Write for ShortWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = buf.len().min(Rc::strong_count(&self.0) + 19);
        self.1.extend_from_slice(&buf[..n]);
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        panic!("only the caller flushes")
    }
}

#[test]
fn short_non_send_io_and_single_worker_and_partial_windows() {
    let plain = source();
    let options = EncodeOptions {
        block_log: 12,
        seekable: true,
        ..EncodeOptions::default()
    };
    for &(workers, slots, len) in &[
        (1, 1, 0),
        (1, 9, BLOCK * 2),
        (2, 3, 0),
        (2, 1, BLOCK * 2),
        (3, 5, BLOCK + 19),
    ] {
        let plain = &plain[..len];
        let expected = serial(plain, options);
        for &backend in Backend::available() {
            let cfg = config(backend, workers, slots);
            let mut archive = ShortWriter(Rc::new(()), Vec::new());
            encode(
                Fragmented(plain, Rc::new(()), false),
                &mut archive as &mut dyn Write,
                options,
                cfg,
            )
            .unwrap();
            assert_eq!(archive.1, expected);
            let mut output = ShortWriter(Rc::new(()), Vec::new());
            decode(
                Fragmented(&archive.1, Rc::new(()), false),
                &mut output,
                DecodeOptions::default(),
                cfg,
            )
            .unwrap();
            assert_eq!(output.1, plain);
        }
    }
}

#[test]
fn rejects_invalid_configuration_without_io_even_in_serial() {
    let mut invalid = vec![
        config(Backend::Crossbeam, 0, 1),
        config(Backend::Crossbeam, Config::MAX_WORKERS + 1, 1),
        config(Backend::Crossbeam, 1, 0),
        config(Backend::Crossbeam, 1, Config::MAX_SLOTS + 1),
    ];
    for backend in [Backend::Flume, Backend::Kanal, Backend::Crossfire, Backend::Rayon] {
        if !Backend::available().contains(&backend) {
            invalid.push(config(backend, 1, 1));
            invalid.push(config(backend, 2, 2));
        }
    }
    for cfg in invalid {
        let mut out = Vec::new();
        let err = encode(&b"source"[..], &mut out, EncodeOptions::default(), cfg).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert!(out.is_empty());
        // An empty reader would produce UnexpectedEof if framing preceded validation.
        let err = decode(io::empty(), io::sink(), DecodeOptions::default(), cfg).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    }
}

fn patch_frame_header(frame: &[u8], block_log: Option<u8>, clear_dictionary: bool) -> Vec<u8> {
    let mut out = frame.to_vec();
    if let Some(log) = block_log {
        out[5] = log;
    }
    if clear_dictionary {
        out[6] &= !64;
        out[7..11].fill(0);
    }
    const GOLD: u64 = 0x9e37_79b9_7f4a_7c15;
    const C: u64 = 0xd2d8_4a61_d2d8_4a61;
    let a = u64::from_le_bytes(out[..8].try_into().unwrap());
    let b = u64::from_le_bytes(out[8..16].try_into().unwrap()) & 0xffff_ffff_ffff;
    let sum = ((a ^ C)
        .wrapping_mul(C)
        .wrapping_add(b)
        .wrapping_add(GOLD)
        .wrapping_mul(GOLD)
        >> 48) as u16;
    out[14..16].copy_from_slice(&sum.to_le_bytes());
    out
}

#[test]
fn warm_pool_isolates_no_dictionary_frame_from_prior_dictionary() {
    let dicts = dictionaries();
    let opts = DecodeOptions {
        dictionaries: &dicts,
        max_output: None,
    };

    // Case (a): Frame 1 uses dict_text across multiple 4 KiB blocks (plus a dict-Huffman frame),
    // and Frame 2 has the same block_log with HAS_DICTIONARY = 0 and literal encoding 3.
    let text_unit = fixtures("dict_seekable_l7.expected");
    let text_multi_plain: Vec<u8> = text_unit.iter().copied().cycle().take(BLOCK * 6).collect();
    let text_multi = serial(
        &text_multi_plain,
        EncodeOptions {
            block_log: 12,
            mode: Mode::Dense,
            checksum: true,
            seekable: true,
            dictionary: Some(&dicts[1]),
            ..Default::default()
        },
    );
    let text_huf_valid = patch_frame_header(&fixtures("dict_seekable_l7.zxc"), Some(12), false);
    assert_eq!(text_huf_valid[16], 1);
    assert_eq!(text_huf_valid[32], 3, "expected dictionary Huffman literals");
    let text_huf_no_dict = patch_frame_header(&text_huf_valid, None, true);
    let text_prefix = [text_multi.as_slice(), &text_huf_valid].concat();
    let text_prefix_plain = [text_multi_plain.as_slice(), &text_unit].concat();

    // Case (b): Frame 1 uses dict_http across multiple 4 KiB blocks,
    // and Frame 2 has the same block_log with HAS_DICTIONARY = 0 and a match before block start.
    let http_unit = fixtures("dict_http.expected");
    let http_multi_plain: Vec<u8> = http_unit.iter().copied().cycle().take(BLOCK * 6).collect();
    let http_prefix = serial(
        &http_multi_plain,
        EncodeOptions {
            block_log: 12,
            mode: Mode::Split,
            checksum: true,
            seekable: true,
            dictionary: Some(&dicts[0]),
            ..Default::default()
        },
    );
    let http_valid = serial(
        &http_unit,
        EncodeOptions {
            block_log: 12,
            mode: Mode::Split,
            checksum: true,
            seekable: true,
            dictionary: Some(&dicts[0]),
            ..Default::default()
        },
    );
    assert_eq!(http_valid[16], 1);
    assert_eq!(http_valid[32], 0, "expected raw literals");
    let http_no_dict = patch_frame_header(&http_valid, None, true);

    for (prefix, prefix_plain, frame2_valid, frame2_plain, frame2_bad, expected_err) in [
        (
            &text_prefix,
            &text_prefix_plain,
            &text_huf_valid,
            &text_unit,
            &text_huf_no_dict,
            "missing dictionary Huffman table",
        ),
        (
            &http_prefix,
            &http_multi_plain,
            &http_valid,
            &http_unit,
            &http_no_dict,
            "match before start of history",
        ),
    ] {
        assert_eq!(prefix[5], frame2_bad[5], "same block_log keeps warm worker pool alive");
        let valid_archive = [prefix.as_slice(), frame2_valid].concat();
        let valid_expected = [prefix_plain.as_slice(), frame2_plain].concat();
        let bad_archive = [prefix.as_slice(), frame2_bad].concat();

        for &backend in Backend::available() {
            for (workers, slots) in [(2, 2), (3, 4)] {
                let cfg = config(backend, workers, slots);

                let mut control = Vec::new();
                decode(&valid_archive[..], &mut control, opts, cfg).unwrap();
                assert_eq!(control, valid_expected, "{backend:?} workers={workers} slots={slots}");

                let mut output = Vec::new();
                let err = decode(&bad_archive[..], &mut output, opts, cfg).unwrap_err();
                assert_eq!(err.kind(), io::ErrorKind::InvalidData, "{backend:?}");
                assert_eq!(err.to_string(), expected_err, "{backend:?}");
                assert_eq!(output, *prefix_plain, "{backend:?} workers={workers} slots={slots}");
            }
        }
    }
}

#[test]
fn favor_decode_speed_is_byte_identical_in_parallel_and_validates_range() {
    let plain = source();
    let dicts = dictionaries();
    for mode in [Mode::Split, Mode::Dense] {
        for dictionary in [None, Some(&dicts[1])] {
            let options = EncodeOptions {
                block_log: 12,
                mode,
                checksum: true,
                seekable: true,
                dictionary,
                favor_decode_speed: Some(25),
                ..Default::default()
            };
            let expected = serial(&plain, options);
            for &backend in Backend::available() {
                let mut archive = Vec::new();
                encode(&plain[..], &mut archive, options, config(backend, 3, 5)).unwrap();
                assert_eq!(archive, expected, "{backend:?} {options:?}");
                let mut decoded = Vec::new();
                decode(
                    &archive[..],
                    &mut decoded,
                    DecodeOptions {
                        dictionaries: &dicts,
                        max_output: Some(plain.len() as u64),
                    },
                    config(backend, 4, 4),
                )
                .unwrap();
                assert_eq!(decoded, plain, "{backend:?} {options:?}");
            }
        }
    }

    for bad_pct in [0u8, 101] {
        let opt = EncodeOptions {
            favor_decode_speed: Some(bad_pct),
            ..Default::default()
        };
        for workers in [1, 3] {
            let mut out = Vec::new();
            let err = encode(&plain[..], &mut out, opt, config(Backend::Crossbeam, workers, 4)).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        }
    }
}

#[test]
fn dense_pricing_variants_are_byte_identical_in_parallel() {
    use zxcide::DensePricing;

    let plain = source();
    let dicts = dictionaries();
    for pricing in [DensePricing::Flat, DensePricing::Adaptive, DensePricing::AdaptiveTokens] {
        for dictionary in [None, Some(&dicts[1])] {
            let options = EncodeOptions {
                block_log: 12,
                mode: Mode::Dense,
                dense_pricing: pricing,
                checksum: true,
                seekable: true,
                dictionary,
                ..Default::default()
            };
            let expected = serial(&plain, options);
            for &backend in Backend::available() {
                let mut archive = Vec::new();
                encode(&plain[..], &mut archive, options, config(backend, 3, 5)).unwrap();
                assert_eq!(
                    archive,
                    expected,
                    "{backend:?} {pricing:?} dict={}",
                    dictionary.is_some()
                );
                let mut decoded = Vec::new();
                decode(
                    &archive[..],
                    &mut decoded,
                    DecodeOptions {
                        dictionaries: &dicts,
                        max_output: Some(plain.len() as u64),
                    },
                    config(backend, 4, 4),
                )
                .unwrap();
                assert_eq!(decoded, plain, "{backend:?} {pricing:?}");
            }
        }
    }
}
