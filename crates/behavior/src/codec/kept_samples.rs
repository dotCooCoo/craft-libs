//! The samples a number field is sized from, kept between frames.
//!
//! A field asks for the samples of its range each time it is measured, and finding them writes up to a few hundred
//! numbers. They depend only on how the codec writes and on the ends of the range, so each thread keeps the ones it
//! found last under exactly those settings. A codec that writes another way, or another range, has samples of its own.

use super::{Codec, NumberCodec};
use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap};
use std::ops::RangeInclusive;
use std::sync::{Arc, OnceLock};

/// The most ranges a thread keeps the samples of.
const MOST_KEPT: usize = 512;

/// The most decimals of a codec whose samples are kept. Texts with more can be of any length.
const MOST_DECIMALS: usize = 64;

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
#[derive(Debug)]
pub(super) struct RangeSamples {
    pub(super) numbers: Vec<f64>,
    texts: OnceLock<Vec<String>>,
}

impl RangeSamples {
    /// The samples of `range`, worked out anew.
    fn new(codec: &NumberCodec, range: &RangeInclusive<f64>) -> Self {
        RangeSamples { numbers: codec.find_range_numbers(range).collect(), texts: OnceLock::new() }
    }

    /// The samples of `range`: the kept ones when this thread has them, else new ones, which it then keeps. A codec
    /// with more than [`MOST_DECIMALS`], or a thread that is ending and has dropped its samples, gets new ones.
    pub(super) fn of(codec: &NumberCodec, range: &RangeInclusive<f64>) -> Arc<Self> {
        if codec.decimals > MOST_DECIMALS {
            return Arc::new(Self::new(codec, range));
        }
        let key = Key::of(codec, range);
        if let Ok(Some(samples)) = KEPT.try_with(|kept| kept.borrow_mut().get(&key)) {
            return samples;
        }
        let samples = Arc::new(Self::new(codec, range));
        // A thread that is ending has nowhere to keep them, and the caller has its samples either way.
        let _ = KEPT.try_with(|kept| kept.borrow_mut().keep(key, Arc::clone(&samples)));
        samples
    }

    /// The text of each number, written when it is first asked for. `codec` is the one the samples were found with.
    pub(super) fn texts(&self, codec: &NumberCodec) -> &[String] {
        self.texts.get_or_init(|| self.numbers.iter().map(|number| codec.format(&Some(*number))).collect())
    }
}

/// The samples of one thread, each with the turn it was last asked for in.
#[derive(Default)]
struct Kept {
    samples: HashMap<Key, (u64, Arc<RangeSamples>)>,
    /// The key asked for in each turn that is the last one of its key, oldest first.
    turns: BTreeMap<u64, Key>,
    turn: u64,
}

impl Kept {
    /// The samples of `key`, which count as the latest from now on.
    fn get(&mut self, key: &Key) -> Option<Arc<RangeSamples>> {
        let (turn, samples) = self.samples.get_mut(key)?;
        self.turns.remove(turn);
        self.turn += 1;
        *turn = self.turn;
        self.turns.insert(self.turn, *key);
        Some(Arc::clone(samples))
    }

    /// Keeps `samples`, in place of the ones not asked for the longest when there is no room.
    fn keep(&mut self, key: Key, samples: Arc<RangeSamples>) {
        if self.samples.len() >= MOST_KEPT
            && let Some((_, oldest)) = self.turns.pop_first()
        {
            self.samples.remove(&oldest);
        }
        self.turn += 1;
        self.turns.insert(self.turn, key);
        self.samples.insert(key, (self.turn, samples));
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

    /// How many ranges this thread keeps the samples of.
    fn held() -> usize {
        KEPT.with_borrow(|kept| {
            assert_eq!(kept.turns.len(), kept.samples.len(), "each kept range has one turn");
            kept.samples.len()
        })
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
            // The two zeros are different ends.
            (0.0, 0.0),
            (-0.0, 0.0),
            (-0.0, -0.0),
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
                let texts = new.texts(&codec()).to_vec();
                assert_eq!((&second.0, &second.1), (&numbers, &texts), "codec {at}, {range:?}: the kept samples are the new ones");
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
        for end in 0..MOST_KEPT + 8 {
            let end = 1000 + end;
            assert_eq!(codec.widest(&(0.0..=end as f64)), end.to_string());
            let (widest, written) = counted(|| codec.widest(&used));
            assert_eq!((widest.as_str(), written), ("1", 0), "after the range to {end}");
            assert!(held() <= MOST_KEPT, "{} ranges after the range to {end}", held());
        }
        let (widest, written) = counted(|| codec.widest(&left));
        assert_eq!(widest, "2", "a range that was dropped is worked out again");
        assert!(written > 0, "the range asked for only once was dropped");
    }

    /// A window that measures as many ranges as are kept, in the same order in each frame, writes them once.
    #[test]
    fn as_many_ranges_as_are_kept_are_written_once() {
        let codec = NumberCodec::new(Reader::new(), 0);
        let frame = || (0..MOST_KEPT).map(|end| codec.widest(&(0.0..=end as f64))).collect::<Vec<_>>();
        forget();
        let (first, _) = counted(frame);
        for _ in 0..2 {
            assert_eq!(counted(frame), (first.clone(), 0));
        }
    }

    /// A caller that writes the numbers its own way does not have the codec write them too.
    #[test]
    fn the_numbers_alone_are_found_without_their_texts() {
        let codec = one_decimal();
        let range = 0.0..=100.0;
        forget();
        let (numbers, written) = counted(|| codec.range_numbers(&range).count());
        assert_eq!(written, 0);
        let (texts, written) = counted(|| codec.range_samples(&range).count());
        assert_eq!((texts, written), (numbers, numbers));
    }

    /// Texts of any length are not held after the caller is done with them.
    #[test]
    fn samples_with_very_many_decimals_are_not_kept() {
        let widest = |decimals: usize| NumberCodec::new(Reader::new(), decimals).fixed().widest(&(0.0..=1.0));
        forget();
        assert!(widest(MOST_DECIMALS + 1).len() > MOST_DECIMALS);
        assert_eq!(held(), 0);
        assert!(widest(MOST_DECIMALS).len() > MOST_DECIMALS);
        assert_eq!(held(), 1);
    }

    /// Asks for samples when its thread ends.
    struct AsksAtTheEnd(std::sync::mpsc::Sender<String>);

    impl Drop for AsksAtTheEnd {
        fn drop(&mut self) {
            let _ = self.0.send(one_decimal().widest(&(0.0..=100.0)));
        }
    }

    /// One value is set before the thread has samples and one after, so one of the two is dropped after the samples in
    /// either order.
    #[test]
    fn a_thread_that_is_ending_still_gets_samples() {
        std::thread_local! {
            static BEFORE: RefCell<Option<AsksAtTheEnd>> = const { RefCell::new(None) };
            static AFTER: RefCell<Option<AsksAtTheEnd>> = const { RefCell::new(None) };
        }
        let (sender, receiver) = std::sync::mpsc::channel();
        let thread = std::thread::spawn(move || {
            BEFORE.set(Some(AsksAtTheEnd(sender.clone())));
            let widest = one_decimal().widest(&(0.0..=100.0));
            AFTER.set(Some(AsksAtTheEnd(sender)));
            widest
        });
        let widest = thread.join().expect("the thread ends");
        assert_eq!(receiver.iter().collect::<Vec<_>>(), [widest.clone(), widest]);
    }
}
