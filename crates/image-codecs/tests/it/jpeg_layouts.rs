//! JPEG files open with the colors they were written with, whatever the sampling of each component and
//! the number of scans.

use craft_image_codecs::{ChannelLayout, decode};
use jpeg_encoder::{ColorType, Encoder, SamplingFactor};

/// Brightness, blue difference and red difference vary from square to square.
const SQUARES: [[u8; 3]; 8] =
    [[208, 48, 48], [48, 160, 64], [48, 80, 208], [232, 232, 232], [24, 24, 24], [232, 200, 40], [160, 64, 176], [80, 176, 200]];

/// 128 × 64 pixels: two rows of four [`SQUARES`], 32 pixels wide and high.
fn pixels() -> Vec<u8> {
    (0..128 * 64).flat_map(|i| SQUARES[i / 128 / 32 * 4 + i % 128 / 32]).collect()
}

/// Checks that `file`, a picture of [`pixels`], is read with the color of each square at its center.
fn assert_squares(file: &[u8], what: &str) {
    let image = decode(file).unwrap_or_else(|e| panic!("{what}: {e}"));
    assert_eq!((image.dimensions(), image.layout()), ((128, 64), ChannelLayout::Rgb), "{what}");
    for (i, want) in SQUARES.iter().enumerate() {
        let center = (i / 4 * 32 + 16) * 128 + i % 4 * 32 + 16;
        let got = &image.data()[center * 3..][..3];
        assert!(got.iter().zip(want).all(|(a, b)| a.abs_diff(*b) <= 8), "{what}, square {i}: {got:?} for {want:?}");
    }
}

/// [`pixels`] as a baseline file with one scan, whose MCUs hold this many blocks, across and down, of
/// the brightness and of each color difference. Each block is flat, so its first coefficient describes
/// it.
fn one_scan(factors: [(u8, u8); 3]) -> Vec<u8> {
    let most = |factor: fn((u8, u8)) -> u8| factors.map(factor).into_iter().map(usize::from).max().unwrap();
    let (wide, high) = (8 * most(|f| f.0), 8 * most(|f| f.1));
    let mut bits = String::new();
    let mut last = [0; 3];
    for (top, left) in (0..64 / high).flat_map(|row| (0..128 / wide).map(move |column| (row * high, column * wide))) {
        let [r, g, b] = SQUARES[top / 32 * 4 + left / 32].map(f64::from);
        let samples = [0.299 * r + 0.587 * g + 0.114 * b - 128.0, -0.1687 * r - 0.3313 * g + 0.5 * b, 0.5 * r - 0.4187 * g - 0.0813 * b];
        for (component, (h, v)) in factors.into_iter().enumerate() {
            for _ in 0..h * v {
                let value = samples[component].round() as i32;
                let step = value - std::mem::replace(&mut last[component], value);
                let size = (u32::BITS - step.unsigned_abs().leading_zeros()) as usize;
                bits += &format!("{size:04b}");
                if size > 0 {
                    bits += &format!("{:0size$b}", if step < 0 { step + (1 << size) - 1 } else { step });
                }
                // The end of the block.
                bits.push('0');
            }
        }
    }
    bits += &"1".repeat(bits.len().next_multiple_of(8) - bits.len());
    let huffman = |class: u8, length: usize, values: &[u8]| {
        let mut codes = [0; 16];
        codes[length - 1] = values.len() as u8;
        [&[0xFF, 0xC4, 0, 19 + values.len() as u8, class << 4][..], &codes, values].concat()
    };
    let mut file = [&b"\xFF\xD8\xFF\xDB\0\x43\0"[..], &[8; 64]].concat();
    let [y, cb, cr] = factors.map(|(h, v)| (h << 4) | v);
    file.extend([0xFF, 0xC0, 0, 17, 8, 0, 64, 0, 128, 3, 1, y, 0, 2, cb, 0, 3, cr, 0]);
    file.extend(huffman(0, 4, &[0, 1, 2, 3, 4, 5, 6, 7, 8]));
    file.extend(huffman(1, 1, &[0]));
    file.extend(*b"\xFF\xDA\0\x0C\x03\x01\0\x02\0\x03\0\0\x3F\0");
    for digits in bits.as_bytes().chunks(8) {
        let byte = digits.iter().fold(0, |value, digit| (value << 1) | (digit - b'0'));
        file.push(byte);
        if byte == 0xFF {
            file.push(0);
        }
    }
    file.extend([0xFF, 0xD9]);
    file
}

/// A file with one scan opens with its colors when a component has fewer samples than the brightness,
/// in either direction, and when it has more.
#[test]
fn a_file_with_one_scan_opens_with_its_colors() {
    for factors in [
        [(1, 1), (1, 1), (1, 1)],
        [(2, 1), (1, 1), (1, 1)],
        [(1, 2), (1, 1), (1, 1)],
        [(2, 2), (1, 1), (1, 1)],
        [(4, 1), (1, 1), (1, 1)],
        [(2, 2), (2, 1), (2, 1)],
        [(2, 2), (1, 2), (1, 2)],
        [(1, 1), (2, 2), (1, 1)],
        [(1, 1), (1, 1), (2, 1)],
        [(2, 1), (1, 2), (1, 1)],
    ] {
        assert_squares(&one_scan(factors), &format!("{factors:?}"));
    }
}

/// A file with a scan for each component opens with its colors, and so does one whose components are
/// red, green and blue.
#[test]
fn a_file_with_a_scan_for_each_component_opens_with_its_colors() {
    let encode = |sampling, separate, ty| {
        let mut file = Vec::new();
        let mut encoder = Encoder::new(&mut file, 90);
        encoder.set_sampling_factor(sampling);
        encoder.set_optimized_huffman_tables(separate);
        encoder.encode(&pixels(), 128, 64, ty).unwrap();
        let scans = file.windows(2).filter(|w| w == b"\xFF\xDA").count();
        assert_eq!(scans, if separate { 3 } else { 1 }, "the scans of {sampling:?}");
        file
    };
    for sampling in [SamplingFactor::R_4_4_4, SamplingFactor::R_4_2_2, SamplingFactor::R_4_4_0, SamplingFactor::R_4_2_0, SamplingFactor::R_4_1_1] {
        assert_squares(&encode(sampling, true, ColorType::Rgb), &format!("{sampling:?}"));
    }
    for separate in [false, true] {
        // The APP14 marker with the transform 0, in place of the JFIF segment, says that the components are the colors.
        let mut file = encode(SamplingFactor::R_4_4_4, separate, ColorType::Ycbcr);
        let jfif = 2..4 + usize::from(u16::from_be_bytes([file[4], file[5]]));
        file.splice(jfif, *b"\xFF\xEE\0\x0EAdobe\0\x64\0\0\0\0\0");
        assert_squares(&file, &format!("red, green and blue, a scan for each component: {separate}"));
    }
}
