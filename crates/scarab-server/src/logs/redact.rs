//! Redacting a log as it streams: the redactor that holds back a possible
//! start of a value until the next chunk shows it is not one, and the
//! one-shot redaction of a failure cause.

use std::sync::Arc;

use crate::base::text::redact::{Core, Sam, Trie};

use crate::logs::values::{Built, PrepareError, ValueSet};
#[cfg(test)]
use crate::logs::CAUSE_NOT_STORED;

/// The shortest start of a part that is redacted because it ends a value,
/// and the shortest part redacted because it lies inside one (residual
/// R-1: a shorter one is stored).
pub const MIN_SUFFIX: usize = 8;

/// What a cut failure cause ends with (the executor marks a message it cut
/// with it).
const CAUSE_CUT: &str = "\u{2026}";

/// Redact a failure cause with the trie of a value set
/// ([`ValueSet::text_automaton`]): every occurrence of a value, with
/// overlapping ones as one `***`, and the trailing interval: an end of the
/// text that is the start of a value is `***`, as at a log's confirmed end.
/// A cause can be cut inside a value (the executor keeps 1,024 bytes of an
/// API server message and ends it with `…`), so the end before a final `…`
/// counts as the end. Its start is not a cut.
pub(crate) fn redact_text_with(trie: &Built<Trie>, text: &str) -> String {
    let (body, cut) = match text.strip_suffix(CAUSE_CUT) {
        Some(body) => (body, CAUSE_CUT),
        None => (text, ""),
    };
    let mut core = Core::text(trie.value.clone());
    let mut out = core.push(body.as_bytes());
    out.extend(core.finish(true));
    out.extend_from_slice(cut.as_bytes());
    String::from_utf8_lossy(&out).into_owned()
}

/// [`redact_text_with`], building the trie on this thread; a set over
/// [`MAX_VALUE_BYTES`] gives [`CAUSE_NOT_STORED`]. Small value sets only.
#[cfg(test)]
fn redact_text(values: &Arc<ValueSet>, text: &str) -> String {
    match futures::executor::block_on(values.text_automaton()) {
        Ok(trie) => redact_text_with(&trie, text),
        Err(_) => CAUSE_NOT_STORED.to_string(),
    }
}

/// Redacts one read of a part of a log source as a stream of chunks, with
/// the values of one ledger generation (a new generation needs a new
/// redactor). ADR-0082 §3: it stores the union of every match.
///
/// What it stores for the bytes `S` it reads: every occurrence of every
/// value; the longest start of `S` of at least [`MIN_SUFFIX`] bytes that
/// ends a value (a read can start inside a value when the kubelet rotated
/// the log file); at a confirmed end, all of `S` when it is
/// [`MIN_SUFFIX`] bytes or longer and lies inside a value with more of the
/// value after it, and the shortest end of `S` that begins a value. Marked
/// ranges that share a byte are one `***`; ranges that only touch are two.
///
/// [`push`](Self::push) emits what no later byte can change, so what it
/// has emitted is a prefix of the output of every continuation of the
/// source: how the source is cut changes when bytes are emitted, never
/// which. After each push it holds at most the longest value less one
/// byte. A read that fails drops the redactor and its held bytes: they may
/// be part of a secret, and the next read sees them again.
pub struct StreamRedactor {
    values: Arc<ValueSet>,
    core: Core,
    /// Holds the automata (and their share of the budget) while the read
    /// lasts; the last redactor of a set to end frees them.
    _automata: (Arc<Built<Trie>>, Arc<Built<Sam>>),
}

impl StreamRedactor {
    /// A redactor whose automata are built within the process budget
    /// ([`LogService::stream_redactor`]).
    pub(super) async fn prepared(
        values: Arc<ValueSet>,
        min_suffix: usize,
    ) -> Result<Self, PrepareError> {
        let (trie, sam) = values.stream_automata().await?;
        let core = Core::stream(trie.value.clone(), sam.value.clone(), min_suffix);
        Ok(Self {
            values,
            core,
            _automata: (trie, sam),
        })
    }

    /// A redactor for one read, its automata built on this thread. Small
    /// value sets only.
    #[cfg(test)]
    fn new(values: Arc<ValueSet>) -> Result<Self, PrepareError> {
        Self::with_min_suffix(values, MIN_SUFFIX)
    }

    /// [`new`](Self::new) with another minimum than [`MIN_SUFFIX`], for
    /// tests that search small inputs.
    #[cfg(test)]
    fn with_min_suffix(values: Arc<ValueSet>, min_suffix: usize) -> Result<Self, PrepareError> {
        futures::executor::block_on(Self::prepared(values, min_suffix))
    }

    /// The generation of the values this redactor uses.
    pub fn gen(&self) -> i64 {
        self.values.gen
    }

    /// The values this redactor uses.
    pub fn values(&self) -> &Arc<ValueSet> {
        &self.values
    }

    /// Redact the next chunk of the source; returns what can be emitted now.
    pub fn push(&mut self, src: &[u8]) -> Vec<u8> {
        self.core.push(src)
    }

    /// The source's end is confirmed: emit the held bytes, with the
    /// whole-part and trailing ranges as `***`.
    pub fn finish_confirmed(self) -> Vec<u8> {
        self.core.finish(true)
    }

    /// The bytes held now.
    #[cfg(test)]
    fn held_len(&self) -> usize {
        self.core.held_len()
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Arc;

    use scarab_engine::MountedValue;

    use super::*;
    use crate::logs::values::{PrepareError, ValueSet, ValuesTooLarge, MAX_VALUE_BYTES};
    use crate::logs::CAUSE_NOT_STORED;
    use proptest::prelude::*;
    use proptest::sample::Index;
    use scarab_engine::MountedValueKind;

    fn set(values: &[&[u8]]) -> Arc<ValueSet> {
        Arc::new(ValueSet::new(
            1,
            values
                .iter()
                .map(|v| MountedValue {
                    kind: MountedValueKind::Secret,
                    value: v.to_vec(),
                    repo: None,
                    minted: None,
                    identity: None,
                })
                .collect(),
        ))
    }

    /// Feed `chunks` through one redactor and return everything it emitted
    /// up to a confirmed end.
    fn run(values: &[&[u8]], chunks: &[&[u8]]) -> Vec<u8> {
        let mut r = StreamRedactor::new(set(values)).unwrap();
        let mut out = Vec::new();
        for c in chunks {
            out.extend(r.push(c));
        }
        out.extend(r.finish_confirmed());
        out
    }

    /// A secret split across two chunks is replaced, as in one chunk.
    #[test]
    fn a_secret_split_across_chunks_is_redacted() {
        assert_eq!(
            run(&[b"token-value"], &[b"tok", b"en-value\n"]),
            b"***\n".to_vec()
        );
        let src = b"a token-value b";
        let chunks: Vec<&[u8]> = src.chunks(1).collect();
        assert_eq!(run(&[b"token-value"], &chunks), b"a *** b".to_vec());
    }

    /// Only a suffix that could start a secret is held; a line ending in
    /// anything else is emitted at once, the first one included. Kills: a
    /// suffix rule that holds the start of every part (a quiet step's first
    /// line would show only when the step ends).
    #[test]
    fn only_the_start_of_a_secret_is_held() {
        let mut r = StreamRedactor::new(set(&[b"token-value"])).unwrap();
        assert_eq!(r.push(b"line one\n"), b"line one\n".to_vec());
        assert_eq!(r.push(b"abc tok"), b"abc ".to_vec());
        assert_eq!(r.push(b"io\n"), b"tokio\n".to_vec());
        assert_eq!(r.finish_confirmed(), Vec::<u8>::new());
    }

    /// The longest value wins, also when a shorter one ends inside the held
    /// part.
    #[test]
    fn the_longest_value_wins_across_chunks() {
        assert_eq!(
            run(&[b"abc", b"abcdef"], &[b"x abc", b"def y"]),
            b"x *** y".to_vec()
        );
        assert_eq!(
            run(&[b"abc", b"abcdef"], &[b"x abc", b"dex"]),
            b"x ***dex".to_vec()
        );
    }

    /// I1 prefix rule (772c34f): at a confirmed end, a held proper prefix
    /// of a value is `***`, never its bytes. Kills: no prefix rule (the old
    /// `finish` emitted the held bytes).
    #[test]
    fn a_confirmed_end_inside_a_value_prefix_stores_stars() {
        assert_eq!(
            run(&[b"token-value"], &[b"ends in token-va"]),
            b"ends in ***".to_vec()
        );
    }

    /// I1 suffix rule (R-1): a part that starts inside a value (a rotated
    /// log file, before the first read or after a `source_restarted` row)
    /// stores the value's tail of at least 8 bytes as `***`. Kills: no
    /// suffix rule at the start of a part.
    #[test]
    fn a_first_part_starting_inside_a_value_stores_stars() {
        let value: &[u8] = b"ghs_0123456789abcdef";
        // The part starts with the last 13 bytes of the value, split.
        assert_eq!(
            run(&[value], &[b"456", b"789abcdef rest\n"]),
            b"*** rest\n".to_vec()
        );
    }

    /// R-1: the suffix rule starts at 8 bytes. Kills: both off-by-one
    /// mutants of `MIN_SUFFIX`.
    #[test]
    fn a_start_that_ends_a_value_is_starred_from_8_bytes() {
        let value: &[u8] = b"ghs_0123456789abcdef";
        assert_eq!(
            run(&[value], &[b"9abcdef rest\n"]),
            b"9abcdef rest\n".to_vec(),
            "7 bytes of a value's end are stored"
        );
        assert_eq!(
            run(&[value], &[b"89abcdef rest\n"]),
            b"*** rest\n".to_vec(),
            "8 bytes of a value's end are `***`"
        );
    }

    /// The stated cost of the suffix rule on every part: output that
    /// begins with 8 or more bytes that end a value shows `***` there,
    /// although the step printed them itself. Pinned so the rule is not
    /// narrowed into storing a value's tail.
    #[test]
    fn output_that_begins_with_the_end_of_a_value_is_starred() {
        assert_eq!(
            run(
                &[b"deploy-to-production"],
                &[b"production deploy started\n"]
            ),
            b"*** deploy started\n".to_vec()
        );
    }

    /// 2599a7b: V1's 8-byte tail is V2's head. A part that starts with V2
    /// stores `***` however the source is cut, as in one chunk; before
    /// the fix the cut after 8 bytes stored `***MNOPQRST`, V2's last 8
    /// bytes. A part that starts with V1's tail and no longer value still
    /// gets `***` once the next bytes show V2 does not match.
    #[test]
    fn a_part_starting_with_a_value_whose_head_ends_another_stores_stars() {
        let values: &[&[u8]] = &[b"abcdefghijkl", b"efghijklMNOPQRST"];
        let src: &[u8] = b"efghijklMNOPQRST";
        assert_eq!(run(values, &[b"efghijkl", b"MNOPQRST"]), b"***".to_vec());
        for cut in 1..src.len() {
            let (a, b) = src.split_at(cut);
            assert_eq!(run(values, &[a, b]), b"***".to_vec(), "cut at {cut}");
        }
        let bytes: Vec<&[u8]> = src.chunks(1).collect();
        assert_eq!(run(values, &bytes), b"***".to_vec(), "one byte per chunk");
        assert_eq!(
            run(values, &[b"efghijkl", b" rest\n"]),
            b"*** rest\n".to_vec()
        );
    }

    /// A start held because a longer value could still match is decided
    /// at a confirmed end with the bytes held: V1's tail is `***`.
    #[test]
    fn a_held_start_at_a_confirmed_end_is_starred() {
        let mut r = StreamRedactor::new(set(&[b"abcdefghijkl", b"efghijklMNOPQRST"])).unwrap();
        assert_eq!(
            r.push(b"efghijkl"),
            Vec::<u8>::new(),
            "held: V2 could match"
        );
        assert_eq!(r.finish_confirmed(), b"***".to_vec());
    }

    // -- properties of the redactor over chunkings --------------------------
    //
    // Value bytes come from `VALUE_BYTES` and filler from `FILLER`, which
    // share no byte and hold no `*`. Values are built to overlap: V1 is a
    // base, V2 starts with an 8-byte or longer tail of V1 (the 2599a7b
    // shape), and optionally V3 is a tail of V1, V4 extends V2, and one
    // free value. Three letters make further overlaps common.

    const VALUE_BYTES: &[u8] = b"abc";

    const FILLER: &[u8] = b"x \n";

    fn bytes_of(
        alphabet: &'static [u8],
        len: std::ops::RangeInclusive<usize>,
    ) -> impl Strategy<Value = Vec<u8>> {
        proptest::collection::vec(proptest::sample::select(alphabet), len)
    }

    fn overlapping_values() -> impl Strategy<Value = Vec<Vec<u8>>> {
        (
            bytes_of(VALUE_BYTES, 9..=16),
            any::<Index>(),
            bytes_of(VALUE_BYTES, 1..=8),
            proptest::option::of(any::<Index>()),
            proptest::option::of(bytes_of(VALUE_BYTES, 1..=4)),
            proptest::option::of(bytes_of(VALUE_BYTES, 2..=12)),
        )
            .prop_map(|(v1, k, ext, v3, v4, free)| {
                let len = v1.len();
                // A tail of V1 of 8..len bytes.
                let tail = |i: Index| v1[len - (8 + i.index(len - 8))..].to_vec();
                let v2 = [tail(k), ext].concat();
                let mut values = vec![v1.clone(), v2.clone()];
                values.extend(v3.map(tail));
                values.extend(v4.map(|t| [v2.clone(), t].concat()));
                values.extend(free);
                values
            })
    }

    /// Sorted cut points of `len` bytes, repeats allowed (empty chunks).
    fn cuts(len: usize) -> impl Strategy<Value = Vec<usize>> {
        proptest::collection::vec(0..=len, 0..=8).prop_map(|mut c| {
            c.sort_unstable();
            c
        })
    }

    fn chunked<'a>(src: &'a [u8], cuts: &[usize]) -> Vec<&'a [u8]> {
        let mut out = Vec::new();
        let mut from = 0;
        for &c in cuts {
            out.push(&src[from..c]);
            from = c;
        }
        out.push(&src[from..]);
        out
    }

    fn redacted(values: &[Vec<u8>], chunks: &[&[u8]]) -> Vec<u8> {
        let values: Vec<&[u8]> = values.iter().map(Vec::as_slice).collect();
        run(&values, chunks)
    }

    /// A source of whole values between filler, which may start with a
    /// value's tail of 8 or more bytes, cut into chunks.
    fn separated_source() -> impl Strategy<Value = (Vec<Vec<u8>>, Vec<u8>, Vec<usize>)> {
        overlapping_values()
            .prop_flat_map(|values| {
                let n = values.len();
                let first = prop_oneof![
                    Just(None),
                    (0..n).prop_map(|i| Some((i, None))),
                    (any::<Index>(), any::<Index>())
                        .prop_map(move |(i, t)| Some((i.index(n), Some(t)))),
                ];
                let groups = proptest::collection::vec((bytes_of(FILLER, 1..=4), 0..n), 0..=4);
                (Just(values), first, groups, bytes_of(FILLER, 0..=4))
            })
            .prop_map(|(values, first, groups, trail)| {
                let mut src = Vec::new();
                match first {
                    None => {}
                    Some((i, None)) => src.extend_from_slice(&values[i]),
                    Some((i, Some(t))) => {
                        // A tail of 8 or more bytes of a value longer than 8.
                        let long: Vec<&Vec<u8>> = values.iter().filter(|v| v.len() > 8).collect();
                        let v = long[i % long.len()];
                        let n = 8 + t.index(v.len() - 8);
                        src.extend_from_slice(&v[v.len() - n..]);
                    }
                }
                for (filler, i) in groups {
                    src.extend(filler);
                    src.extend_from_slice(&values[i]);
                }
                src.extend(trail);
                (values, src)
            })
            .prop_flat_map(|(values, src)| {
                let len = src.len();
                (Just(values), Just(src), cuts(len))
            })
    }

    /// What the redactor must store for a [`separated_source`]: every run
    /// of value bytes is `***`, filler is copied.
    fn separated_reference(src: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut in_value = false;
        for &b in src {
            if VALUE_BYTES.contains(&b) {
                if !in_value {
                    out.extend_from_slice(b"***");
                }
                in_value = true;
            } else {
                out.push(b);
                in_value = false;
            }
        }
        out
    }

    proptest! {
        #![proptest_config(ProptestConfig {
            cases: 256,
            max_shrink_iters: 1024,
            ..ProptestConfig::default()
        })]

        /// No value byte is stored, however the source is cut: each whole
        /// value, and a part's leading value tail of 8 or more bytes, is
        /// `***`. Kills 2599a7b (V2's end stored after V1's tail) and any
        /// redactor that stores a value consistently in clear.
        #[test]
        fn any_chunking_stores_the_reference_output((values, src, cuts) in separated_source()) {
            prop_assert_eq!(redacted(&values, &chunked(&src, &cuts)), separated_reference(&src));
        }

        /// Any cut of any source of value and filler bytes (short tails,
        /// heads, values run together) stores what the source in one chunk
        /// stores, so a re-read cut differently matches the stored digests.
        #[test]
        fn any_chunking_stores_what_one_chunk_stores(
            (values, src, cuts) in overlapping_values().prop_flat_map(|values| {
                (Just(values), bytes_of(b"abcx \n", 0..=48))
            }).prop_flat_map(|(values, src)| {
                let len = src.len();
                (Just(values), Just(src), cuts(len))
            })
        ) {
            prop_assert_eq!(
                redacted(&values, &chunked(&src, &cuts)),
                redacted(&values, &[&src])
            );
        }
    }

    // -- ADR-0082 §3: the union of matches ----------------------------------
    //
    // `reference` is a brute force of §3's definition: no automaton. Every
    // window against every value, every leading length, every whole-part
    // and trailing start; intervals that share a byte merge, touching ones
    // do not.

    fn set_of(values: &[Vec<u8>]) -> Arc<ValueSet> {
        let v: Vec<&[u8]> = values.iter().map(Vec::as_slice).collect();
        set(&v)
    }

    /// The marked intervals of `src`. `lead`: a stream (the leading and,
    /// at a confirmed end, the whole-part interval); `confirmed`: a
    /// confirmed end (the trailing interval).
    fn intervals(
        values: &[Vec<u8>],
        src: &[u8],
        lead: bool,
        confirmed: bool,
        min: usize,
    ) -> Vec<(usize, usize)> {
        let vals: Vec<&[u8]> = values
            .iter()
            .map(Vec::as_slice)
            .filter(|v| !v.is_empty())
            .collect();
        let mut iv = Vec::new();
        for v in &vals {
            for i in 0..(src.len() + 1).saturating_sub(v.len()) {
                if &src[i..i + v.len()] == *v {
                    iv.push((i, i + v.len()));
                }
            }
        }
        if lead {
            let n = vals
                .iter()
                .flat_map(|v| {
                    (min..=v.len().min(src.len())).filter(move |&m| src[..m] == v[v.len() - m..])
                })
                .max();
            if let Some(n) = n {
                iv.push((0, n));
            }
            let inside = vals.iter().any(|v| {
                v.len() > src.len() && (0..v.len() - src.len()).any(|i| &v[i..i + src.len()] == src)
            });
            if confirmed && src.len() >= min && inside {
                iv.push((0, src.len()));
            }
        }
        if confirmed {
            let p = (0..src.len()).find(|&p| {
                vals.iter()
                    .any(|v| v.len() > src.len() - p && v.starts_with(&src[p..]))
            });
            if let Some(p) = p {
                iv.push((p, src.len()));
            }
        }
        iv
    }

    fn render(src: &[u8], mut iv: Vec<(usize, usize)>) -> Vec<u8> {
        iv.sort_unstable();
        let mut spans: Vec<(usize, usize)> = Vec::new();
        for (s, e) in iv {
            match spans.last_mut() {
                Some(last) if s < last.1 => last.1 = last.1.max(e),
                _ => spans.push((s, e)),
            }
        }
        let mut out = Vec::new();
        let mut i = 0;
        for (s, e) in spans {
            out.extend_from_slice(&src[i..s]);
            out.extend_from_slice(b"***");
            i = e;
        }
        out.extend_from_slice(&src[i..]);
        out
    }

    /// What a stream redactor with minimum `min` stores for `src` up to a
    /// confirmed end.
    fn reference(values: &[Vec<u8>], src: &[u8], min: usize) -> Vec<u8> {
        render(src, intervals(values, src, true, true, min))
    }

    /// What one read records: the output and, after each push, the bytes
    /// read, everything emitted so far and the bytes held.
    struct Recorded {
        out: Vec<u8>,
        pushes: Vec<(usize, Vec<u8>, usize)>,
    }

    fn record(values: &Arc<ValueSet>, chunks: &[&[u8]], min: usize) -> Recorded {
        let mut r = StreamRedactor::with_min_suffix(values.clone(), min).unwrap();
        let mut out = Vec::new();
        let mut read = 0;
        let mut pushes = Vec::new();
        for c in chunks {
            out.extend(r.push(c));
            read += c.len();
            pushes.push((read, out.clone(), r.held_len()));
        }
        out.extend(r.finish_confirmed());
        Recorded { out, pushes }
    }

    /// Every check of one source against the reference: the output of one
    /// byte per push and of `chunks` equals it; after every push of
    /// either, what was emitted is a prefix of the reference of the whole
    /// source and of the bytes read so far with a confirmed end, it is
    /// what one byte per push had emitted after the same bytes, and at
    /// most the longest value less one byte is held.
    fn check_source(
        values: &[Vec<u8>],
        set: &Arc<ValueSet>,
        src: &[u8],
        chunks: &[&[u8]],
        min: usize,
    ) -> Result<(), String> {
        let want = reference(values, src, min);
        let longest = values.iter().map(Vec::len).max().unwrap_or(0);
        let one: Vec<&[u8]> = src.chunks(1).collect();
        // Holds the automata, so each run reuses them (they are freed with
        // their last reader).
        let _keep = StreamRedactor::with_min_suffix(set.clone(), min).unwrap();
        let base = record(set, &one, min);
        let by_read: HashMap<usize, Vec<u8>> = base
            .pushes
            .iter()
            .map(|(k, e, _)| (*k, e.clone()))
            .collect();
        for rec in [&base, &record(set, chunks, min)] {
            if rec.out != want {
                return Err(format!(
                    "stored {:?}, reference {:?}",
                    String::from_utf8_lossy(&rec.out),
                    String::from_utf8_lossy(&want)
                ));
            }
            for (k, emitted, held) in &rec.pushes {
                if !want.starts_with(emitted)
                    || !reference(values, &src[..*k], min).starts_with(emitted)
                {
                    return Err(format!("after {k} bytes emitted {emitted:?}"));
                }
                if *k > 0 && by_read.get(k).is_some_and(|b| b != emitted) {
                    return Err(format!(
                        "after {k} bytes the emitted bytes depend on the cut"
                    ));
                }
                if *held > longest.saturating_sub(1) {
                    return Err(format!("{held} bytes held after {k}"));
                }
            }
        }
        Ok(())
    }

    /// A small xorshift generator: the property tests draw a seed and
    /// build value sets and sources of chosen shapes from it.
    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
        fn below(&mut self, n: usize) -> usize {
            (self.next() % n.max(1) as u64) as usize
        }
        fn range(&mut self, lo: usize, hi: usize) -> usize {
            lo + self.below(hi - lo + 1)
        }
        fn word(&mut self, alphabet: &[u8], lo: usize, hi: usize) -> Vec<u8> {
            let n = self.range(lo, hi);
            (0..n)
                .map(|_| alphabet[self.below(alphabet.len())])
                .collect()
        }
    }

    /// `a` then `b`, sharing the longest end of `a` that begins `b`.
    fn glue(a: &[u8], b: &[u8]) -> Vec<u8> {
        let k = (0..=a.len().min(b.len()))
            .rev()
            .find(|&k| a.ends_with(&b[..k]))
            .unwrap_or(0);
        [a, &b[k..]].concat()
    }

    /// A value set of one of seven shapes (free values, a prefix chain, a
    /// suffix chain, repeats of a word, infixes of one value, lengths
    /// `min - 1`, `min`, `min + 1` and 1, rotations) over a one- to
    /// three-letter alphabet, some with `*` or `\n`.
    fn gen_values(rng: &mut Rng, min: usize) -> (Vec<Vec<u8>>, &'static [u8]) {
        const ALPHABETS: [&[u8]; 6] = [b"a", b"ab", b"a*", b"a\n", b"abc", b"ab*\n"];
        let a = ALPHABETS[rng.below(ALPHABETS.len())];
        let hi = if min < 8 { 6 } else { 20 };
        let values = match rng.below(7) {
            0 => (0..rng.range(1, 4)).map(|_| rng.word(a, 1, hi)).collect(),
            1 => {
                let v = rng.word(a, min + 1, hi + 4);
                (0..rng.range(1, 4))
                    .map(|_| v[..rng.range(1, v.len())].to_vec())
                    .collect()
            }
            2 => {
                let v = rng.word(a, min + 1, hi + 4);
                (0..rng.range(1, 4))
                    .map(|_| v[rng.below(v.len())..].to_vec())
                    .collect()
            }
            3 => {
                let u = rng.word(a, 1, 3);
                vec![
                    u.repeat(rng.range(1, 8)),
                    u.repeat(rng.range(1, 8)),
                    rng.word(a, 1, hi),
                ]
            }
            4 => {
                let v = rng.word(a, min + 2, hi + 6);
                let mut out = vec![v.clone()];
                for _ in 0..rng.range(1, 3) {
                    let i = rng.below(v.len());
                    let j = rng.range(i + 1, v.len());
                    out.push(v[i..j].to_vec());
                }
                out
            }
            5 => vec![
                rng.word(a, min, min),
                rng.word(
                    a,
                    min.saturating_sub(1).max(1),
                    min.saturating_sub(1).max(1),
                ),
                rng.word(a, min + 1, min + 1),
                rng.word(a, 1, 1),
            ],
            _ => {
                let v = rng.word(a, min + 1, hi);
                let j = rng.range(1, v.len() - 1);
                let rot = [&v[j..], &v[..j]].concat();
                let tail = [&v[j..], &rng.word(a, 1, hi)[..]].concat();
                vec![v, rot, tail]
            }
        };
        (values, a)
    }

    /// A source of random bytes, or values glued with their overlap
    /// shared, that may start inside a value (a tail or an infix) and end
    /// inside one, with filler `x` between.
    fn gen_source(rng: &mut Rng, values: &[Vec<u8>], alphabet: &[u8]) -> Vec<u8> {
        if rng.below(4) == 0 {
            let mut a = alphabet.to_vec();
            a.push(b'x');
            return rng.word(&a, 0, 40);
        }
        let mut src = Vec::new();
        if rng.below(10) < 6 {
            let v = &values[rng.below(values.len())];
            let i = rng.below(v.len());
            src = if rng.below(10) < 6 {
                v[i..].to_vec()
            } else {
                v[i..rng.range(i + 1, v.len())].to_vec()
            };
        }
        for _ in 0..rng.range(0, 4) {
            if rng.below(10) < 3 {
                src.push(b'x');
            }
            let mut v = values[rng.below(values.len())].clone();
            if rng.below(10) < 3 {
                v = v[rng.below(v.len())..].to_vec();
            }
            if rng.below(10) < 3 {
                v.truncate(rng.range(1, v.len()));
            }
            src = if rng.below(10) < 7 {
                glue(&src, &v)
            } else {
                [src, v].concat()
            };
        }
        src
    }

    /// Cuts of `src` at random points, with empty chunks.
    fn gen_chunks<'a>(rng: &mut Rng, src: &'a [u8]) -> Vec<&'a [u8]> {
        let mut cuts: Vec<usize> = (0..rng.below(11))
            .map(|_| rng.below(src.len() + 1))
            .collect();
        cuts.sort_unstable();
        chunked(src, &cuts)
    }

    proptest! {
        #![proptest_config(ProptestConfig {
            cases: 512,
            ..ProptestConfig::default()
        })]

        /// ADR-0082 §3: for value sets built to overlap and sources glued
        /// from them, with the minimum at 8 and lowered to 1, 2 or 3, the
        /// redactor stores the brute-force reference however the source is
        /// cut; after every push its output is a prefix of the reference of
        /// every continuation, the same for every cut, and it holds at most
        /// the longest value less one byte. Kills: deciding one match and
        /// skipping past it (2599a7b, 32c3c10); a span closed while a value
        /// starting before `h` could extend it; touching spans merged; the
        /// whole-part interval missing.
        #[test]
        fn the_redactor_stores_the_union_of_matches(seed in any::<u64>(), m in 0usize..4) {
            let min = [1, 2, 3, 8][m];
            let mut rng = Rng(seed | 1);
            let (values, alphabet) = gen_values(&mut rng, min);
            let src = gen_source(&mut rng, &values, alphabet);
            let chunks = gen_chunks(&mut rng, &src);
            let set = set_of(&values);
            if let Err(e) = check_source(&values, &set, &src, &chunks, min) {
                prop_assert!(false, "values {:?} source {:?} chunks {:?}: {}", values, src, chunks, e);
            }
            // A whole text: occurrences only.
            let text = String::from_utf8(src.clone()).expect("ASCII alphabets");
            prop_assert_eq!(
                redact_text(&set, &text).into_bytes(),
                render(&src, intervals(&values, &src, false, true, min))
            );
        }
    }

    /// Every set of one or two values of 1 to 4 bytes over `ab` against
    /// every source of up to 8 bytes over `ab`, with the minimum lowered to
    /// 2: one byte per push, the whole source in one push and a cut in the
    /// middle, every check of [`check_source`]. 465 sets by 511 sources;
    /// the references are computed once per set. Kills what the property
    /// test can miss by sampling.
    #[test]
    fn every_small_value_set_and_source_stores_the_reference() {
        const MIN: usize = 2;
        let words: Vec<Vec<u8>> = (1..=4usize)
            .flat_map(|n| {
                (0..1usize << n).map(move |bits| {
                    (0..n)
                        .map(|i| {
                            if bits >> (n - 1 - i) & 1 == 1 {
                                b'b'
                            } else {
                                b'a'
                            }
                        })
                        .collect()
                })
            })
            .collect();
        let sources: Vec<Vec<u8>> = (0..=8usize)
            .flat_map(|n| {
                (0..1usize << n).map(move |bits| {
                    (0..n)
                        .map(|i| {
                            if bits >> (n - 1 - i) & 1 == 1 {
                                b'b'
                            } else {
                                b'a'
                            }
                        })
                        .collect()
                })
            })
            .collect();
        // The index of a source in `sources`: by length, then by bits.
        let index = |s: &[u8]| -> usize {
            let bits = s
                .iter()
                .fold(0usize, |acc, &b| acc << 1 | usize::from(b == b'b'));
            (1 << s.len()) - 1 + bits
        };
        let mut sets: Vec<Vec<Vec<u8>>> = words.iter().map(|w| vec![w.clone()]).collect();
        for i in 0..words.len() {
            for j in i + 1..words.len() {
                sets.push(vec![words[i].clone(), words[j].clone()]);
            }
        }
        assert_eq!(sets.len(), 465);
        let mut runs = 0usize;
        for values in &sets {
            let set = set_of(values);
            let _keep = StreamRedactor::with_min_suffix(set.clone(), MIN).unwrap();
            let longest = values.iter().map(Vec::len).max().unwrap();
            let refs: Vec<Vec<u8>> = sources.iter().map(|s| reference(values, s, MIN)).collect();
            for src in &sources {
                let want = &refs[index(src)];
                let one: Vec<&[u8]> = src.chunks(1).collect();
                let base = record(&set, &one, MIN);
                assert_eq!(&base.out, want, "{values:?} on {src:?}");
                for (k, emitted, held) in &base.pushes {
                    assert!(want.starts_with(emitted), "{values:?} on {src:?} at {k}");
                    assert!(
                        refs[index(&src[..*k])].starts_with(emitted),
                        "{values:?} on {src:?}: confirmed end at {k}"
                    );
                    assert!(*held < longest, "{values:?} on {src:?}: {held} held at {k}");
                }
                assert_eq!(
                    &record(&set, &[src], MIN).out,
                    want,
                    "{values:?} on {src:?}"
                );
                let (a, b) = src.split_at(src.len() / 2);
                let cut = record(&set, &[a, b], MIN);
                assert_eq!(&cut.out, want, "{values:?} on {a:?}|{b:?}");
                if !a.is_empty() {
                    assert_eq!(
                        cut.pushes[0].1,
                        base.pushes[a.len() - 1].1,
                        "{values:?} on {a:?}|{b:?}"
                    );
                }
                runs += 3;
            }
        }
        assert_eq!(runs, 465 * 511 * 3);
    }

    /// The breaks the 0.7.0 code and §1 stored a value's bytes for (ADR-0082
    /// §3 table, 2599a7b, 32c3c10) store one `***`, in one chunk, one byte
    /// per chunk and at every two-chunk cut.
    #[test]
    fn the_breaks_of_one_match_at_a_time_store_one_run_of_stars() {
        type Case<'a> = (&'a [&'a [u8]], &'a [u8], &'a [u8]);
        let cases: [Case; 4] = [
            (
                &[b"abcdefghijkl", b"efghijklMNOPQRST"],
                b"efghijklMNOP",
                b"***",
            ),
            (
                &[b"abcdefghijkl", b"ijklXYZW1234"],
                b"efghijklXYZW1234 rest\n",
                b"*** rest\n",
            ),
            (
                &[b"user:hunter2pw", b"hunter2pw-and-more-secret"],
                b"dsn=user:hunter2pw-and-more-secret\n",
                b"dsn=***\n",
            ),
            (
                &[b"abcdefghijkl", b"efghijklMNOPQRST"],
                b"cdefghijklMNOPQRST",
                b"***",
            ),
        ];
        for (values, src, want) in cases {
            let owned: Vec<Vec<u8>> = values.iter().map(|v| v.to_vec()).collect();
            assert_eq!(reference(&owned, src, MIN_SUFFIX), want, "reference");
            assert_eq!(run(values, &[src]), want, "{src:?}");
            let bytes: Vec<&[u8]> = src.chunks(1).collect();
            assert_eq!(run(values, &bytes), want, "{src:?} one byte per chunk");
            for cut in 1..src.len() {
                let (a, b) = src.split_at(cut);
                assert_eq!(run(values, &[a, b]), want, "{src:?} cut at {cut}");
            }
        }
        // The overlap leak in the middle of a log, before 0.7.0 too.
        assert_eq!(
            redact_text(
                &set(&[b"user:hunter2pw", b"hunter2pw-and-more-secret"]),
                "dsn=user:hunter2pw-and-more-secret"
            ),
            "dsn=***"
        );
    }

    /// A failure cause cut inside a secret value (the executor keeps 1,024
    /// bytes of an API server message and ends it with `…`) stores `***`
    /// for the value's first bytes, before the `…` or at the text's end.
    /// Kills: no trailing rule for a cause (red team m-c).
    #[test]
    fn a_cause_cut_inside_a_value_stars_its_start() {
        let values = set(&[b"hunter2-secret-value"]);
        let cut = format!("{} token hunter2-sec\u{2026}", "x".repeat(1000));
        assert_eq!(
            redact_text(&values, &cut),
            format!("{} token ***\u{2026}", "x".repeat(1000))
        );
        assert_eq!(redact_text(&values, "token hunter2-sec"), "token ***");
        assert_eq!(redact_text(&values, "a hunter2-secret-value b"), "a *** b");
        // A `…` in the middle is text, not a cut.
        assert_eq!(redact_text(&values, "h\u{2026} ok"), "h\u{2026} ok");
    }

    /// The whole-part interval: a part that lies wholly inside a value (a
    /// rotation between two lines of a multi-line value, and the process
    /// ended) is `***` from 8 bytes; 7 bytes are stored (R-1). Kills: no
    /// whole-part interval; it applied below the minimum.
    #[test]
    fn a_part_wholly_inside_a_value_is_starred_from_8_bytes() {
        let value: &[u8] = b"0123456789abcdefghij";
        assert_eq!(run(&[value], &[b"456789abcdef"]), b"***");
        assert_eq!(run(&[value], &[b"4567", b"89ab", b"cdef"]), b"***");
        assert_eq!(run(&[value], &[b"3456789"]), b"3456789");
        let pem: &[u8] =
            b"-----BEGIN KEY-----\nMIIEvQIBADANBgkq\nhkiG9w0BAQEFAASC\nBKcwggSjAgEAAoIB\n-----END KEY-----\n";
        assert_eq!(
            run(&[pem], &[b"MIIEvQIBADANBgkq\n", b"hkiG9w0BAQEFAASC\n"]),
            b"***"
        );
        // Residual, as in 0.7.0: value bytes that neither end the value nor
        // end the part (more output follows them) are no interval.
        assert_eq!(
            run(&[value], &[b"456789abcdef rest\n"]),
            b"456789abcdef rest\n"
        );
    }

    /// Spans that only touch stay two `***` (0.7.0 stored them so, and
    /// merging would change the digests of ordinary logs), also when the
    /// first is open, a leading interval, or the second a trailing one.
    #[test]
    fn touching_spans_stay_separate() {
        assert_eq!(run(&[b"abc", b"def"], &[b"abcdef\n"]), b"******\n");
        assert_eq!(run(&[b"tok"], &[b"toktok\n"]), b"******\n");
        assert_eq!(run(&[b"ab", b"abX", b"cd"], &[b"ab", b"cd"]), b"******");
        assert_eq!(
            run(&[b"XXXXabcdefgh", b"tok"], &[b"abcdefghtok!"]),
            b"******!"
        );
        assert_eq!(run(&[b"tok", b"abZ"], &[b"tokab"]), b"******");
        // A leading interval that absorbs two spans and is extended by a
        // third is one run.
        assert_eq!(
            run(
                &[b"XXabcdefghij", b"bc", b"ef", b"ijKL"],
                &[b"abcdefghijKL."]
            ),
            b"***."
        );
    }

    /// Intervals that share a byte are one `***`: overlapping occurrences
    /// of one value, a chain of values, and a value that repeats a word
    /// (`abab` printed twice is one run; 0.7.0 stored `******`).
    #[test]
    fn overlapping_values_store_one_run() {
        assert_eq!(run(&[b"aa"], &[b"aaa\n"]), b"***\n");
        assert_eq!(run(&[b"abc", b"bcde", b"de"], &[b"abcde\n"]), b"***\n");
        assert_eq!(run(&[b"abab"], &[b"x abababab\n"]), b"x ***\n");
        assert_eq!(run(&[b"aaaa"], &[b"x aaaaaaaaa\n"]), b"x ***\n");
        assert_eq!(
            run(&[b"abc", b"abcdef", b"cde"], &[b"x abcde", b"y"]),
            b"x ***y"
        );
    }

    /// A set over [`MAX_VALUE_BYTES`] redacts nothing and builds nothing:
    /// no stream redactor, and a text is replaced with
    /// [`CAUSE_NOT_STORED`]. A set at the cap is allowed. Kills: a cap
    /// that redacts the first bytes of a value and stores the rest.
    #[test]
    fn a_set_over_the_cap_redacts_nothing_and_builds_nothing() {
        let big = vec![b'q'; MAX_VALUE_BYTES - 3];
        let over = set(&[&big, b"tok1"]);
        assert_eq!(over.value_bytes(), MAX_VALUE_BYTES + 1);
        assert_eq!(
            StreamRedactor::new(over.clone()).err(),
            Some(PrepareError::TooLarge(ValuesTooLarge {
                bytes: MAX_VALUE_BYTES + 1
            }))
        );
        assert_eq!(redact_text(&over, "a tok1 b"), CAUSE_NOT_STORED);
        assert_eq!(over.built(), (false, false));
        let at = set(&[&big, b"tok"]);
        assert_eq!(at.value_bytes(), MAX_VALUE_BYTES);
        assert!(at.check_size().is_ok());
    }

    /// A value starting with `***` is redacted like any other value.
    #[test]
    fn a_value_starting_with_stars_is_redacted() {
        assert_eq!(
            run(&[b"***secret"], &[b"a ***secret b\n"]),
            b"a *** b\n".to_vec()
        );
    }
}
