use std::io::{self, Read, Write};
use zxcide::{DecodeOptions, Decoder, Dictionary, EncodeOptions, Mode, decode, encode};

struct Drip<'a>(&'a [u8], bool);
impl Read for Drip<'_> {
    fn read(&mut self, b: &mut [u8]) -> io::Result<usize> {
        self.1 = !self.1;
        if self.1 {
            return Err(io::ErrorKind::Interrupted.into());
        }
        let n = b.len().min(3);
        self.0.read(&mut b[..n])
    }
}
struct Short(Vec<u8>);
impl Write for Short {
    fn write(&mut self, b: &[u8]) -> io::Result<usize> {
        let n = b.len().min(3);
        self.0.extend_from_slice(&b[..n]);
        Ok(n)
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
#[test]
fn boundaries_and_fragmented_io() {
    let mut seed = 0x123456789abcdefu64;
    let noise: Vec<u8> = (0..70000)
        .map(|_| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed as u8
        })
        .collect();
    for mode in [Mode::Split, Mode::Packed, Mode::Dense] {
        for n in [0, 1, 127, 210, 215, 216, 217, 255, 256, 4095, 4096, 4097, 65535, 65536] {
            let opt = EncodeOptions {
                block_log: 12,
                mode,
                checksum: n % 2 == 0,
                seekable: n % 2 == 1,
                ..Default::default()
            };
            let plain = &noise[..n];
            let mut reference = Vec::new();
            encode(plain, &mut reference, opt).unwrap();
            let mut frame = Short(Vec::new());
            encode(Drip(plain, false), &mut frame, opt).unwrap();
            assert_eq!(frame.0, reference);
            let mut output = Short(Vec::new());
            decode(Drip(&frame.0, false), &mut output, Default::default()).unwrap();
            assert_eq!(output.0, plain);
        }
    }
}
#[test]
fn concatenation_resets_dictionary_and_index() {
    const V: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../tests/conformance/v9/valid/");
    let load = |p: &str| std::fs::read(format!("{V}{p}")).unwrap();
    let ds = ["dict_text.zxd", "dict_id_zero.zxd"].map(|p| Dictionary::from_bytes(&load(p)).unwrap());
    let names = ["dict_seekable_l7", "multiblock_checksum", "empty", "dict_id_zero"];
    let data = names.map(|p| load(&format!("{p}.zxc"))).concat();
    let expected = names.map(|p| load(&format!("{p}.expected"))).concat();
    let opt = DecodeOptions {
        dictionaries: &ds,
        max_output: Some(expected.len() as u64),
    };
    let mut plain = Vec::new();
    decode(&data[..], &mut plain, opt).unwrap();
    assert_eq!(plain, expected);
    for garbage in [vec![0], vec![0; 3], vec![0; 4]] {
        assert!(decode(&[&data[..], &garbage].concat()[..], io::sink(), opt).is_err());
    }
    assert!(
        decode(
            &data[..],
            io::sink(),
            DecodeOptions {
                max_output: Some(expected.len() as u64 - 1),
                ..opt
            }
        )
        .is_err()
    );
}
#[test]
fn verification_precedes_block_write() {
    let mut frame = Vec::new();
    encode(&b"some short test input"[..], &mut frame, Default::default()).unwrap();
    for end in 0..frame.len() {
        assert!(decode(&frame[..end], io::sink(), Default::default()).is_err());
    }
    frame[24] ^= 1;
    let mut out = Vec::new();
    assert!(decode(&frame[..], &mut out, Default::default()).is_err());
    assert!(out.is_empty());
}
#[test]
fn density_sections_roundtrip() {
    const SRC: &[u8] = include_bytes!("../../../tests/conformance/v9/valid/spl_pivco_wide_l7.expected");
    let mut archive = Vec::new();
    encode(
        SRC,
        &mut archive,
        EncodeOptions {
            mode: Mode::Dense,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(archive[16], 1);
    assert_eq!(archive[32], 2, "expected inline Huffman literals");
    let mut plain = Vec::new();
    decode(&archive[..], &mut plain, Default::default()).unwrap();
    assert_eq!(plain, SRC);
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
fn no_dictionary_followup_frame_cannot_use_prior_dictionary() {
    const V: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../tests/conformance/v9/valid/");
    let load = |p: &str| std::fs::read(format!("{V}{p}")).unwrap();
    let dict_text = Dictionary::from_bytes(&load("dict_text.zxd")).unwrap();
    let dict_http = Dictionary::from_bytes(&load("dict_http.zxd")).unwrap();
    let dicts = [dict_text, dict_http];
    let opt = DecodeOptions {
        dictionaries: &dicts,
        max_output: None,
    };

    // Case (a): Frame 2 uses literal encoding 3 (shared dictionary Huffman table).
    let text_plain = load("dict_seekable_l7.expected");
    let text_frame = patch_frame_header(&load("dict_seekable_l7.zxc"), Some(12), false);
    assert_eq!(text_frame[16], 1);
    assert_eq!(text_frame[32], 3, "expected dictionary Huffman literals");
    let text_no_dict = patch_frame_header(&text_frame, None, true);

    // Case (b): Frame 2 references a match offset before the start of the block (off > pos).
    let http_plain = load("dict_http.expected");
    let mut http_frame = Vec::new();
    encode(
        &http_plain[..],
        &mut http_frame,
        EncodeOptions {
            block_log: 12,
            mode: Mode::Split,
            checksum: true,
            seekable: true,
            dictionary: Some(&dicts[1]),
            favor_decode_speed: None,
        },
    )
    .unwrap();
    assert_eq!(http_frame[16], 1);
    assert_eq!(http_frame[32], 0, "expected raw literals");
    let http_no_dict = patch_frame_header(&http_frame, None, true);

    for (frame1, frame2_valid, frame2_bad, plain1, expected_err) in [
        (
            &text_frame,
            &text_frame,
            &text_no_dict,
            &text_plain,
            "missing dictionary Huffman table",
        ),
        (
            &http_frame,
            &http_frame,
            &http_no_dict,
            &http_plain,
            "match before start of history",
        ),
    ] {
        assert_eq!(frame1[5], frame2_bad[5], "same block_log forces buffer reuse");

        // Control: keeping HAS_DICTIONARY on Frame 2 decodes cleanly.
        let mut control = Vec::new();
        decode(&[frame1.as_slice(), frame2_valid].concat()[..], &mut control, opt).unwrap();
        assert_eq!(control, [plain1.as_slice(), plain1].concat());

        let concat = [frame1.as_slice(), frame2_bad].concat();

        // One-shot decode: Frame 1 is emitted, Frame 2 fails without leaking Frame 1's dict.
        let mut out = Vec::new();
        let err = decode(&concat[..], &mut out, opt).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert_eq!(err.to_string(), expected_err);
        assert_eq!(out, *plain1);

        // Reused Decoder across both concatenated frames and separate calls.
        let mut decoder = Decoder::default();
        out.clear();
        let err = decoder.decode(&concat[..], &mut out, opt).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert_eq!(err.to_string(), expected_err);
        assert_eq!(out, *plain1);

        out.clear();
        decoder.decode(&frame1[..], &mut out, opt).unwrap();
        assert_eq!(out, *plain1);
        let mut out2 = Vec::new();
        let err = decoder.decode(&frame2_bad[..], &mut out2, opt).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert_eq!(err.to_string(), expected_err);
        assert!(out2.is_empty());

        // Decoder remains usable after rejecting the isolated no-dict frame.
        out.clear();
        decoder.decode(&frame1[..], &mut out, opt).unwrap();
        assert_eq!(out, *plain1);
    }
}
