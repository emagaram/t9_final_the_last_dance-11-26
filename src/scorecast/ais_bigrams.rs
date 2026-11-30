use std::{
    sync::Mutex,
    time::{Duration, Instant},
};

use bincode::{Decode, Encode};
use rayon::prelude::*;
use tracing::{debug, info, Span};

use crate::{
    general::{key_path::KeyPath, set32::Set32},
    globals::NUM_LETTERS,
    scorecast::scorecast::{Scorecast, ScorecastEncodeable, UpdateTimes},
    util::set32_to_string,
};

const NUM_BIGRAMS: usize = NUM_LETTERS * (NUM_LETTERS - 1) / 2;

#[derive(Debug, Clone)]
pub struct AISBigrams {
    scorecasts: [Scorecast; NUM_BIGRAMS],
}

// Scorecast holds a DashMap, so (like Scorecast::save/read) each one goes through ScorecastEncodeable.
// The array length is fixed, so no length prefix is written.
impl Encode for AISBigrams {
    fn encode<E: bincode::enc::Encoder>(
        &self,
        encoder: &mut E,
    ) -> Result<(), bincode::error::EncodeError> {
        for scorecast in &self.scorecasts {
            ScorecastEncodeable::from_scorecast(scorecast).encode(encoder)?;
        }
        Ok(())
    }
}

impl<Context> Decode<Context> for AISBigrams {
    fn decode<D: bincode::de::Decoder<Context = Context>>(
        decoder: &mut D,
    ) -> Result<Self, bincode::error::DecodeError> {
        let mut scorecasts = Vec::with_capacity(NUM_BIGRAMS);
        for _ in 0..NUM_BIGRAMS {
            scorecasts.push(ScorecastEncodeable::decode(decoder)?.convert_to_scorecast());
        }
        Ok(Self {
            scorecasts: scorecasts
                .try_into()
                .unwrap_or_else(|_| unreachable!("decoded exactly NUM_BIGRAMS scorecasts")),
        })
    }
}
bincode::impl_borrow_decode!(AISBigrams);

impl AISBigrams {
    /// `excluded` letters are ignored by every bigram's scorecast, but can still be in the bigram itself.
    pub fn new(target_num_keys: usize, excluded: Set32) -> Self {
        Self {
            // A bigram's scorecast only covers the keys other than the bigram, so it has one key fewer to place
            scorecasts: std::array::from_fn(|_| Scorecast::new(target_num_keys - 1, excluded)),
        }
    }

    /// Triangular index of a 2-letter set: (lo, hi) with lo < hi -> hi*(hi-1)/2 + lo.
    fn bigram_index(bigram: Set32) -> usize {
        debug_assert_eq!(bigram.count_ones(), 2, "bigram must have exactly 2 letters");
        let lo = bigram.min_item().unwrap() as usize;
        let hi = bigram.max_item().unwrap() as usize;
        hi * (hi - 1) / 2 + lo
    }

    /// Inverse of `bigram_index`: hi is the largest h with h*(h-1)/2 <= idx, lo is the remainder.
    fn bigram_from_index(idx: usize) -> Set32 {
        debug_assert!(idx < NUM_BIGRAMS, "bigram index out of range");
        let mut hi = 1;
        while (hi + 1) * hi / 2 <= idx {
            hi += 1;
        }
        let lo = idx - hi * (hi - 1) / 2;
        Set32::EMPTY.add(lo as u32).add(hi as u32)
    }

    /// Records `score` = interaction of `bigram` with the letters on the other keys, under `other_letters`
    /// minus the excluded letters.
    pub fn update_bigram_base_scores(&self, bigram: Set32, other_letters: Set32, score: f32) {
        debug_assert!(other_letters.intersect(bigram).is_empty());
        self.scorecasts[Self::bigram_index(bigram)]
            .update_current_base_scores(other_letters, score);
    }
    /// Lower bound on the interaction of `bigram` with the keys still to be placed, given `other_letters` on the
    /// other placed keys.
    pub fn get_bigram_score(&self, bigram: Set32, other_letters: Set32) -> Option<f32> {
        self.scorecasts[Self::bigram_index(bigram)]
            .get_score_target_num_keys(other_letters.union(bigram))
    }

    /// AIS of `path`: the sum of `get_bigram_score` over every bigram within each key, e.g. ABC DE -> AB, AC, BC,
    /// DE. A bigram with no bound adds 0.
    pub fn get_path_score(&self, path: &KeyPath) -> f32 {
        path.keys
            .iter()
            .flat_map(|key| key.subsets_of_size(2))
            .filter_map(|bigram| self.get_bigram_score(bigram, path.key_set.difference(bigram)))
            .sum()
    }

    /// Sets the bound `get_bigram_score` returns for `bigram` when `remaining` letters are left to place
    #[cfg(test)]
    pub(crate) fn insert_bigram_estimate(&mut self, bigram: Set32, remaining: Set32, score: f32) {
        self.scorecasts[Self::bigram_index(bigram)]
            .partial_estimates_target_num_keys
            .insert(remaining, score);
    }

    /// Call at the end of every layer. A layer n node records its n other keys, so layer 0 (a lone bigram)
    /// records nothing and is skipped. Table i then holds covers by i+1 other keys, the way `Scorecast` counts them.
    ///
    /// The bigrams run in parallel, so each logs one line with its times when it finishes, in finishing order. The
    /// summary compares the wall time to `busy`, the sum of every bigram's time.
    pub fn update_all(&mut self, layer: usize, threshold: f32) {
        if layer == 0 {
            return;
        }
        let threads = rayon::current_num_threads();
        info!(layer, bigrams = NUM_BIGRAMS, threads, "Updating AIS bigram scorecasts");
        let start = Instant::now();
        // Rayon's threads don't inherit the caller's span, so without this the bigram lines print outside the layer
        let span = Span::current();
        // Held while logging, so `done` counts up line by line
        let done = Mutex::new(0);
        let times: Vec<UpdateTimes> = self
            .scorecasts
            .par_iter_mut()
            .enumerate()
            .map(|(idx, scorecast)| {
                let _enter = span.enter();
                // Not parallel: already one scorecast per thread. Not can_drop: interactions are plain collision
                // scores, which never drop when a letter is added.
                let times = scorecast.update(threshold, false, false);
                let mut done = done.lock().unwrap();
                *done += 1;
                debug!(
                    bigram = %set32_to_string(Self::bigram_from_index(idx)),
                    done = format_args!("{}/{}", *done, NUM_BIGRAMS),
                    total = ?times.total,
                    pad = ?times.pad,
                    prep = ?times.prep,
                    dfs = ?times.dfs,
                    collect = ?times.collect,
                    recorded = times.recorded,
                    estimates = times.estimates,
                    "Updated bigram scorecast"
                );
                times
            })
            .collect();

        let sum = |step: fn(&UpdateTimes) -> Duration| times.iter().map(step).sum::<Duration>();
        let mut totals: Vec<Duration> = times.iter().map(|t| t.total).collect();
        totals.sort_unstable();
        let slowest = (0..NUM_BIGRAMS).max_by_key(|&idx| times[idx].total).unwrap();
        info!(
            layer,
            wall = ?start.elapsed(),
            threads,
            busy = ?sum(|t| t.total),
            pad = ?sum(|t| t.pad),
            prep = ?sum(|t| t.prep),
            dfs = ?sum(|t| t.dfs.iter().sum()),
            collect = ?sum(|t| t.collect),
            fastest = ?totals[0],
            median = ?totals[NUM_BIGRAMS / 2],
            slowest = ?times[slowest].total,
            slowest_bigram = %set32_to_string(Self::bigram_from_index(slowest)),
            "Updated AIS bigram scorecasts"
        );
    }
}

// abc def ghi jkl mn op qr st uv wx yz '

// cargo test --release --lib ais_bigrams
#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        create_set32_str, create_set32s_vec,
        evaluation::{
            evaluate::config_to_opt_letter_map_fast,
            final_evaluate::{
                final_evaluate::{all_paths_minus_one, final_evaluate_bigrams},
                path_scores::PathScores,
                scores_hm_tree::{gen_hm_dyn_tree_new, gen_hm_static_tree32},
                scores_hm_tree_node::StaticTrie32,
            },
        },
        general::partition_id::PartitionId,
        scorecast::scorecast::ScorecastEncodeable,
        settings::AIS_BIGRAM_EXCLUDED_CHARS,
        util::{compare_letters, ALPHABET_SET32},
    };
    use gxhash::HashMap as GxHashMap;
    use std::collections::HashMap;

    fn excluded() -> Set32 {
        create_set32_str!(AIS_BIGRAM_EXCLUDED_CHARS)
    }

    #[test]
    fn bigram_index_is_bijective() {
        let mut seen = [false; NUM_BIGRAMS];
        for bigram in ALPHABET_SET32.subsets_of_size(2) {
            let idx = AISBigrams::bigram_index(bigram);
            assert!(!seen[idx], "duplicate index {idx}");
            assert_eq!(AISBigrams::bigram_from_index(idx), bigram);
            seen[idx] = true;
        }
        assert!(seen.iter().all(|&s| s));
    }

    /// Snapshot of what `update_current_base_scores` has recorded for one bigram's scorecast.
    fn recorded(bigrams: &AISBigrams, bigram: Set32) -> HashMap<Set32, f32> {
        ScorecastEncodeable::from_scorecast(&bigrams.scorecasts[AISBigrams::bigram_index(bigram)])
            .current_pathkey_scores
    }

    #[test]
    fn update_turns_off_excluded_letters() {
        let bigrams = AISBigrams::new(10, excluded());
        let bigram = create_set32_str!("ae");

        // 'z' is excluded: recorded under "ts", and both writes land on the same entry
        bigrams.update_bigram_base_scores(bigram, create_set32_str!("tsz"), 1.0);
        bigrams.update_bigram_base_scores(bigram, create_set32_str!("ts"), 2.0);
        let scores = recorded(&bigrams, bigram);
        assert_eq!(scores.len(), 1);
        assert_eq!(scores.get(&create_set32_str!("ts")), Some(&1.0));

        // Only the target bigram's scorecast is touched
        assert!(recorded(&bigrams, create_set32_str!("at")).is_empty());

        // Excluded letters are allowed in the bigram itself
        let excluded_bigram = create_set32_str!("az");
        bigrams.update_bigram_base_scores(excluded_bigram, create_set32_str!("ts"), 1.0);
        assert_eq!(
            recorded(&bigrams, excluded_bigram).get(&create_set32_str!("ts")),
            Some(&1.0)
        );
    }

    #[test]
    fn encode_decode_round_trip() {
        let mut bigrams = AISBigrams::new(10, excluded());
        let bigram = create_set32_str!("ae");
        bigrams.update_bigram_base_scores(bigram, create_set32_str!("ts"), 2.0);
        bigrams.scorecasts[AISBigrams::bigram_index(bigram)]
            .partial_estimates_target_num_keys
            .insert(create_set32_str!("no"), 3.0);

        let bytes = bincode::encode_to_vec(&bigrams, bincode::config::standard()).unwrap();
        let (decoded, len): (AISBigrams, usize) =
            bincode::decode_from_slice(&bytes, bincode::config::standard()).unwrap();

        assert_eq!(len, bytes.len());
        assert_eq!(recorded(&decoded, bigram), recorded(&bigrams, bigram));
        let idx = AISBigrams::bigram_index(bigram);
        assert_eq!(
            decoded.scorecasts[idx].partial_estimates_target_num_keys,
            bigrams.scorecasts[idx].partial_estimates_target_num_keys
        );
        // One key fewer than the layout: the bigram itself
        assert!(decoded.scorecasts.iter().all(|s| s.target_num_keys == 9));
        assert!(decoded
            .scorecasts
            .iter()
            .all(|s| ScorecastEncodeable::from_scorecast(s).excluded == excluded()));
    }

    #[test]
    fn update_keeps_minimum_score() {
        let bigrams = AISBigrams::new(10, excluded());
        let bigram = create_set32_str!("ae");
        for score in [3.0, 1.5, 2.0] {
            bigrams.update_bigram_base_scores(bigram, create_set32_str!("ts"), score);
        }
        assert_eq!(
            recorded(&bigrams, bigram).get(&create_set32_str!("ts")),
            Some(&1.5)
        );
    }

    #[test]
    fn get_bigram_score_looks_up_complement_without_excluded_letters() {
        let mut bigrams = AISBigrams::new(2, excluded());
        let bigram = create_set32_str!("ae");
        let placed = create_set32_str!("aets");
        let complement = ALPHABET_SET32.difference(placed);

        let scorecast = &mut bigrams.scorecasts[AISBigrams::bigram_index(bigram)];
        scorecast
            .partial_estimates_target_num_keys
            .insert(complement.difference(excluded()), 4.0);
        // Decoy: the complement with excluded letters still in it must not be used
        scorecast
            .partial_estimates_target_num_keys
            .insert(complement, 99.0);

        assert_eq!(
            bigrams.get_bigram_score(bigram, create_set32_str!("ts")),
            Some(4.0)
        );
    }

    #[test]
    fn get_path_score_sums_every_bigram_in_every_key() {
        let mut bigrams = AISBigrams::new(10, Set32::EMPTY);
        let path = KeyPath::from_set_path(create_set32s_vec!("abc,de"));
        // Each bigram's bound is looked up under the letters the path doesn't use
        let complement = ALPHABET_SET32.difference(path.key_set);
        for (bigram, score) in [
            ("ab", 1.0),
            ("ac", 2.0),
            ("bc", 4.0),
            ("de", 8.0),
            ("ad", 99.0),
        ] {
            bigrams.insert_bigram_estimate(create_set32_str!(bigram), complement, score);
        }
        // "ad" spans two keys, so it isn't counted
        assert_eq!(bigrams.get_path_score(&path), 15.0);

        // Only "bc" has a bound for this complement, so the other bigrams add 0
        let path = KeyPath::from_set_path(create_set32s_vec!("abc,fg"));
        let complement = ALPHABET_SET32.difference(path.key_set);
        bigrams.insert_bigram_estimate(create_set32_str!("bc"), complement, 0.5);
        assert_eq!(bigrams.get_path_score(&path), 0.5);
    }

    fn canonical(mut path: Vec<Set32>) -> Vec<Set32> {
        path.sort_by(|a, b| compare_letters(*b, *a));
        path
    }

    /// `final_evaluate_bigrams` on `path`, after scoring every minus-one sub-path into `preds`.
    fn dp_path_scores(
        path: &[Set32],
        preds: &mut GxHashMap<PartitionId, PathScores>,
        tree: &GxHashMap<Set32, StaticTrie32>,
    ) -> PathScores {
        let id = PartitionId::from_keys(path);
        if let Some(scores) = preds.get(&id) {
            return scores.clone();
        }
        for sub_path in all_paths_minus_one(path) {
            dp_path_scores(&canonical(sub_path), preds, tree);
        }
        let key_set = path.iter().fold(Set32::EMPTY, |acc, key| acc.union(*key));
        let letter_map = config_to_opt_letter_map_fast(path.iter());
        let scores = final_evaluate_bigrams(path, key_set, &letter_map, preds, tree, false)
            .expect("every sub-path was scored first");
        preds.insert(id, scores.clone());
        scores
    }

    /// The interaction `evaluate_node` records for `bigram` in `keys`
    fn interaction(
        keys: Vec<Set32>,
        bigram: Set32,
        preds: &mut GxHashMap<PartitionId, PathScores>,
        tree: &GxHashMap<Set32, StaticTrie32>,
    ) -> f32 {
        let scores = dp_path_scores(&canonical(keys), preds, tree);
        let total = scores
            .bigram_totals()
            .find(|(b, _)| *b == bigram)
            .unwrap()
            .1;
        total
    }

    // Runs one real partial-estimate round. Its letters are at the end of the alphabet, which have the lowest bits,
    // so the dense tables have 2^5 entries.
    // RUSTFLAGS="-Awarnings" cargo test --release --lib bigram_bound_matches_best_completion -- --nocapture
    #[test]
    fn bigram_bound_matches_best_completion() {
        // Each pair of w-z on one key, next to an ab key, adds 1
        let wxyz = create_set32_str!("wxyz");
        let mut conditionals: GxHashMap<Set32, Vec<(PartitionId, f64)>> = GxHashMap::default();
        for pair in wxyz.subsets_of_size(2) {
            let ab = create_set32_str!("ab");
            conditionals
                .entry(ab.union(pair))
                .or_default()
                .push((PartitionId::from_keys(&[ab, pair]), 1.0));
        }
        let tree = gen_hm_static_tree32(gen_hm_dyn_tree_new(conditionals));
        let mut preds = GxHashMap::default();

        // Only w-z count, which keeps the DP small
        let ab = create_set32_str!("ab");
        let threshold = 100.0;
        let mut bigrams = AISBigrams::new(4, ALPHABET_SET32.difference(wxyz));

        // Layer 0: a lone [ab] has no other keys
        bigrams.update_all(0, threshold);
        // Layer 1: every [ab, k]
        for size in 2..=wxyz.count_ones() {
            for k in wxyz.subsets_of_size(size) {
                let score = interaction(vec![ab, k], ab, &mut preds, &tree);
                bigrams.update_bigram_base_scores(ab, k, score);
            }
        }
        // update_all(1, ..) for ab alone, the other 350 bigrams would each run the DP for nothing
        // Not parallel, not can_drop
        bigrams.scorecasts[AISBigrams::bigram_index(ab)].update(threshold, false, false);

        // [ab, gh] leaves 2 of the 4 keys for wxyz. A 3+1 split puts the last letter on its own key.
        let best = ["wx,yz", "wy,xz", "wz,xy", "wxy", "wxz", "wyz", "xyz"]
            .into_iter()
            .map(|keys| {
                let mut keys = create_set32s_vec!(keys);
                keys.push(ab);
                interaction(keys, ab, &mut preds, &tree)
            })
            .fold(f32::INFINITY, f32::min);
        assert_eq!(best, 2.0);

        // Pieces add up exactly here, so the bound is tight. A single wxyz key (6) or 3 keys (1) would be wrong.
        assert_eq!(
            bigrams.get_bigram_score(ab, create_set32_str!("gh")),
            Some(best)
        );
    }
}
