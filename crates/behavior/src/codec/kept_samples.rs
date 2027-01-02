//! The samples a number field is sized from, kept between frames.
//!
//! A field asks for the samples of its range each time it is measured, and finding them writes up to a few hundred
//! numbers. They depend only on how the codec writes and on the ends of the range, so each thread keeps the ones it
//! found last under exactly those settings. A codec that writes another way, or another range, has samples of its own.

use super::{Codec, NumberCodec};
use std::cell::RefCell;
use std::collections::HashMap;
use std::ops::RangeInclusive;
use std::sync::Arc;

/// The entries a thread keeps before it starts to drop the ones not asked for lately. At most twice as many are held.
const MOST_RECENT: usize = 256;

/// Everything the samples of a range depend on.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct Key {
    mark: char,
    decimals: usize,
    fixed: bool,
    truncate_display: Option<usize>,
    least: Option<usize>,
    zoom: bool,
    round_trip_f32: bool,
    plus: bool,
    low: u64,
    high: u64,
}

impl Key {
    fn of(codec: &NumberCodec, range: &RangeInclusive<f64>) -> Self {
        // Every field is named, so a new one is either part of the key or listed here as one that only reads text.
        let NumberCodec {
            reader,
            decimals,
            fixed,
            truncate_display,
            least,
            zoom,
            round_trip_f32,
            plus,
            custom: _,
            primary: _,
            share: _,
            signed_zoom: _,
            colon_ratio: _,
            empty: _,
            unreadable: _,
            numeric_only: _,
            refuse_letters: _,
            keep_unit_text: _,
            keep_marks: _,
            absolute_plus: _,
            whole_percent: _,
            strict: _,
            leading: _,
        } = codec;
        Key {
            mark: reader.decimal_separator(),
            decimals: *decimals,
            fixed: *fixed,
            truncate_display: *truncate_display,
            least: *least,
            zoom: *zoom,
            round_trip_f32: *round_trip_f32,
            plus: *plus,
            low: range.start().to_bits(),
            high: range.end().to_bits(),
        }
    }
}

/// The numbers a range is sized from and the codec's text of each, in the same order.
#[derive(Debug, PartialEq)]
pub(super) struct RangeSamples {
    pub(super) numbers: Vec<f64>,
    pub(super) texts: Vec<String>,
}

impl RangeSamples {
    /// The samples of `range`, worked out anew.
    fn new(codec: &NumberCodec, range: &RangeInclusive<f64>) -> Self {
        let numbers: Vec<f64> = codec.find_range_numbers(range).collect();
        let texts = numbers.iter().map(|number| codec.format(&Some(*number))).collect();
        RangeSamples { numbers, texts }
    }

    /// The samples of `range`: the kept ones when this thread has them, else new ones, which it then keeps.
    pub(super) fn of(codec: &NumberCodec, range: &RangeInclusive<f64>) -> Arc<Self> {
        let key = Key::of(codec, range);
        if let Some(samples) = KEPT.with_borrow_mut(|kept| kept.get(&key)) {
            return samples;
        }
        let samples = Arc::new(Self::new(codec, range));
        KEPT.with_borrow_mut(|kept| kept.keep(key, Arc::clone(&samples)));
        samples
    }
}

/// The samples of one thread. When `recent` is full it becomes `older`, and the `older` ones before it are dropped.
#[derive(Default)]
struct Kept {
    recent: HashMap<Key, Arc<RangeSamples>>,
    older: HashMap<Key, Arc<RangeSamples>>,
}

impl Kept {
    /// The samples of `key`, which count as recent from now on.
    fn get(&mut self, key: &Key) -> Option<Arc<RangeSamples>> {
        if let Some(samples) = self.recent.get(key) {
            return Some(Arc::clone(samples));
        }
        let samples = self.older.remove(key)?;
        self.keep(*key, Arc::clone(&samples));
        Some(samples)
    }

    fn keep(&mut self, key: Key, samples: Arc<RangeSamples>) {
        if self.recent.len() >= MOST_RECENT {
            self.older = std::mem::take(&mut self.recent);
        }
        self.recent.insert(key, samples);
    }
}

std::thread_local! {
    static KEPT: RefCell<Kept> = RefCell::default();
}

#[cfg(test)]
std::thread_local! {
    /// How many numbers the codecs of this thread have written.
    static WRITTEN: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Counts one written number.
#[cfg(test)]
pub(super) fn count_written() {
    WRITTEN.set(WRITTEN.get() + 1);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::quantity::Reader;

    /// The result of `work` and how many numbers it wrote.
    fn counted<T>(work: impl FnOnce() -> T) -> (T, usize) {
        let before = WRITTEN.get();
        let result = work();
        (result, WRITTEN.get() - before)
    }

    /// Drops what an earlier test on this thread kept.
    fn forget() {
        KEPT.with_borrow_mut(|kept| *kept = Kept::default());
    }

    fn one_decimal() -> NumberCodec {
        NumberCodec::new(Reader::new(), 1)
    }

    /// A field builds its codec anew for every frame. The second frame gets the samples of the first, and both are
    /// what the codec finds without the kept ones.
    #[test]
    fn a_second_frame_gets_the_same_samples_and_writes_no_number() {
        let codecs: [fn() -> NumberCodec; 6] = [
            || NumberCodec::new(Reader::new(), 0),
            || NumberCodec::new(Reader::new().decimal(',').group('.').unit("mm", 72.0 / 25.4), 3).at_most(2),
            || NumberCodec::new(Reader::new(), 12).fixed(),
            || NumberCodec::new(Reader::new(), 3).truncate_display(11).explicit_plus(),
            || NumberCodec::new(Reader::new(), 3).round_trip_f32(true),
            || NumberCodec::new(Reader::new(), 2).zoom_typing().at_least(1),
        ];
        let millimeters = 25.4 / 72.0;
        let ranges = [
            (0.0, 100.0),
            (0.0, 1296.0 * millimeters),
            (-16383.0 * millimeters, 16383.0 * millimeters),
            (-200_000.0, -100_000.0),
            // A reversed range, and one with a single number.
            (100.0, 0.0),
            (5.0, 5.0),
            (-0.0, 0.0),
            // Ends too large for a fraction, and open ones.
            (0.0, 1e16),
            (f64::MIN, f64::MAX),
            (0.0, f64::INFINITY),
            (f64::NEG_INFINITY, f64::INFINITY),
            (f64::NAN, 1.0),
        ];
        forget();
        for (at, codec) in codecs.iter().enumerate() {
            for (low, high) in ranges {
                let range = RangeInclusive::new(low, high);
                let frame = || {
                    let codec = codec();
                    let numbers: Vec<u64> = codec.range_numbers(&range).map(f64::to_bits).collect();
                    (numbers, codec.range_samples(&range).collect::<Vec<_>>(), codec.widest(&range))
                };
                let (first, written) = counted(frame);
                assert!(written > 0, "codec {at}, {range:?}: the first frame writes its samples");
                let (second, written) = counted(frame);
                assert_eq!(written, 0, "codec {at}, {range:?}: the second frame writes no number");
                assert_eq!(second, first, "codec {at}, {range:?}");

                let new = RangeSamples::new(&codec(), &range);
                let numbers: Vec<u64> = new.numbers.iter().map(|number| number.to_bits()).collect();
                assert_eq!((&second.0, &second.1), (&numbers, &new.texts), "codec {at}, {range:?}: the kept samples are the new ones");
            }
        }
    }

    /// Each setting that changes how a number is written, and each end of the range, gives its own samples at once, and
    /// the samples from before the change are still right after it.
    #[test]
    fn a_change_of_the_codec_or_the_range_gives_new_samples_at_once() {
        let range = 0.004..=0.25;
        let base = ["0", "0.2", "0.1", "0.1"];
        let rows: [(&str, NumberCodec, RangeInclusive<f64>, &[&str]); 11] = [
            ("decimal mark", NumberCodec::new(Reader::new().decimal(','), 1), range.clone(), &["0", "0,2", "0,1", "0,1"]),
            ("decimals", NumberCodec::new(Reader::new(), 2), range.clone(), &["0", "0.25", "0.01", "0.24"]),
            ("fixed", one_decimal().fixed(), range.clone(), &["0.0", "0.2", "0.1", "0.1"]),
            ("least", one_decimal().at_least(1), range.clone(), &["0.0", "0.2", "0.1", "0.1"]),
            ("cut display", one_decimal().truncate_display(0), range.clone(), &["0", "0"]),
            ("zoom", one_decimal().zoom_typing(), range.clone(), &["0.004", "0.2", "0.1", "0.1"]),
            ("f32", one_decimal().round_trip_f32(true), range.clone(), &["0.004", "0.25", "0.104", "0.15"]),
            ("plus", one_decimal().explicit_plus(), range.clone(), &["0", "+0.2", "+0.1", "+0.1"]),
            ("high end", one_decimal(), 0.004..=2.0, &["0", "2", "0.1", "1.9"]),
            ("low end", one_decimal(), -2.0..=0.25, &["-2", "0.2", "-1.9", "0.1"]),
            ("reversed", one_decimal(), RangeInclusive::new(0.25, 0.004), &["0.2", "0", "0.1", "0.1"]),
        ];
        let texts = |codec: &NumberCodec, range: &RangeInclusive<f64>| codec.range_samples(range).collect::<Vec<_>>();
        forget();
        assert_eq!(texts(&one_decimal(), &range), base);
        for (change, codec, changed, expected) in rows {
            assert_eq!(texts(&codec, &changed), expected, "{change}");
            assert_eq!(texts(&one_decimal(), &range), base, "{change}: back to the first codec and range");
        }
    }

    /// A range that changes in every frame, as one that follows a drag does, adds no more than the limit, and a field
    /// beside it that stays the same keeps its samples.
    #[test]
    fn many_ranges_stay_within_the_limit_and_keep_the_samples_in_use() {
        let codec = NumberCodec::new(Reader::new(), 0);
        let (used, left) = (0.0..=1.0, 0.0..=2.0);
        forget();
        assert_eq!(codec.widest(&left), "2");
        assert_eq!(codec.widest(&used), "1");
        for end in 0..MOST_RECENT * 3 {
            let end = 1000 + end;
            assert_eq!(codec.widest(&(0.0..=end as f64)), end.to_string());
            let (widest, written) = counted(|| codec.widest(&used));
            assert_eq!((widest.as_str(), written), ("1", 0), "after the range to {end}");
            let (recent, older) = KEPT.with_borrow(|kept| (kept.recent.len(), kept.older.len()));
            assert!(recent <= MOST_RECENT && older <= MOST_RECENT, "{recent} recent and {older} older after the range to {end}");
        }
        let (widest, written) = counted(|| codec.widest(&left));
        assert_eq!(widest, "2", "a range that was dropped is worked out again");
        assert!(written > 0, "the range asked for only once was dropped");
    }
}
