use dashmap::DashMap;
use std::cmp::min;
use std::collections::HashMap;
use std::fs::{rename, File};
use std::io::{BufReader, BufWriter};
use std::path::Path;
use std::time::{Duration, Instant};
use tracing::{debug, warn};

use crate::general::set32::Set32;
use crate::globals::NUM_LETTERS;
use crate::settings::SCORECAST_THREAD_NUMS;
use crate::util::ALPHABET_SET32;
use bincode::{config, Decode, Encode};

use rayon::prelude::*;

#[derive(Debug, Clone, Encode, Decode)]
pub struct ScorecastEncodeable {
    /// Given a Set32 with num of current keys equal to last completed layers, returns the smallest score for that Set32 assuming target_num_keys as the final number of keys.
    pub partial_estimates_target_num_keys: HashMap<Set32, f32>,
    pub pathkey_scores_by_layer: Vec<HashMap<Set32, f32>>, // Base scores for each layer, used to create new scores
    pub target_num_keys: usize,
    pub excluded: Set32,
    pub current_pathkey_scores: HashMap<Set32, f32>, // Current base scores to update base_scores
}

impl ScorecastEncodeable {
    pub fn convert_to_scorecast(self) -> Scorecast {
        Scorecast {
            partial_estimates_target_num_keys: self.partial_estimates_target_num_keys,
            pathkey_scores_by_layer: self.pathkey_scores_by_layer,
            target_num_keys: self.target_num_keys,
            excluded: self.excluded,
            current_pathkey_scores: self.current_pathkey_scores.clone().into_iter().collect(),
        }
    }
    pub fn from_scorecast(scorecast: &Scorecast) -> Self {
        Self {
            partial_estimates_target_num_keys: scorecast.partial_estimates_target_num_keys.clone(),
            pathkey_scores_by_layer: scorecast.pathkey_scores_by_layer.clone(),
            target_num_keys: scorecast.target_num_keys,
            excluded: scorecast.excluded,
            current_pathkey_scores: scorecast
                .current_pathkey_scores
                .clone()
                .into_iter()
                .collect(),
        }
    }
}

/// Bytes of one dense per-letter-set table, which every scorecast thread allocates
const TABLE_BYTES: u64 = (std::mem::size_of::<f32>() as u64) << NUM_LETTERS;

/// `SCORECAST_THREAD_NUMS` for the layer, capped to what fits in available memory: each thread holds one table,
/// and the previous step's result takes one more. Call it after allocating the step's `min_after_table`, so the
/// available memory already leaves it out. The result is the same for any count.
fn scorecast_thread_count(layer: usize) -> usize {
    threads_that_fit(
        SCORECAST_THREAD_NUMS[layer.min(SCORECAST_THREAD_NUMS.len() - 1)],
        TABLE_BYTES,
        TABLE_BYTES,
    )
}

/// `wanted` capped to how many threads fit in available memory when each holds `bytes_per_thread`, after `reserved`
/// more. At least 1.
pub(crate) fn threads_that_fit(wanted: usize, bytes_per_thread: u64, reserved: u64) -> usize {
    let Ok(mut system) = sysinfo::System::new() else {
        return wanted;
    };
    system.refresh_memory();
    let fit = (system.available_memory().saturating_sub(reserved) / bytes_per_thread) as usize;
    if fit < wanted {
        warn!(
            wanted,
            fit,
            available_memory = system.available_memory(),
            "Fewer scorecast threads to fit in memory"
        );
    }
    wanted.min(fit).max(1)
}

/// For each set s, the lowest value in `values` among the sets the estimate DFS can visit after s: s plus one or more
/// letters later than all of s's letters. Infinity if none of them has a value.
fn min_after_table(values: &[f32]) -> Vec<f32> {
    let mut min_after = vec![f32::INFINITY; values.len()];
    // A set's children have one more bit, so a larger index: going down, every child is done before its parent
    for s in (0..values.len()).rev() {
        let set = Set32(s as u32);
        let mut lowest = f32::INFINITY;
        // Later letters have lower indices: the same children dfs visits. The empty set's go up to the table size.
        for i in 0..set.min_item().unwrap_or(values.len().trailing_zeros()) {
            let child = set.add(i).0 as usize;
            // f32::min returns the other argument when one is NaN, so a child with no value only passes on
            // the sets after it
            lowest = lowest.min(values[child]).min(min_after[child]);
        }
        min_after[s] = lowest;
    }
    min_after
}

/// How long each step of one `Scorecast::update` took, and how much it read and wrote
#[derive(Debug, Clone, Default)]
pub struct UpdateTimes {
    pub total: Duration,
    /// `update_pathkey_scores_by_layer`: the layer's recorded scores, padded with single letters
    pub pad: Duration,
    /// Allocating the dense table and sorting every layer's base scores
    pub prep: Duration,
    /// One entry per DFS round, in order. The first round only copies a table, so it has no entry.
    pub dfs: Vec<Duration>,
    /// Computing `min_after_table`, summed over the DFS rounds and included in `dfs`. Zero unless `can_drop`.
    pub min_after: Duration,
    /// Converting the dense table to `partial_estimates_target_num_keys`
    pub collect: Duration,
    /// Letter sets recorded for the layer by `update_current_base_scores`
    pub recorded: usize,
    /// Size of `partial_estimates_target_num_keys` after the update
    pub estimates: usize,
}

#[derive(Debug, Clone)]
pub struct Scorecast {
    /// Given a Set32 with num of current keys equal to last completed layers, returns the smallest score for that Set32 assuming target_num_keys as the final number of keys.
    pub partial_estimates_target_num_keys: HashMap<Set32, f32>,
    /// Same as partial estimates but num of current keys is higher to allow each completed layer to not contribute to the key count.
    pub pathkey_scores_by_layer: Vec<HashMap<Set32, f32>>, // Base scores for each layer, used to create new scores
    pub target_num_keys: usize,
    /// Letters this scorecast ignores: writes have them turned off, and reads look up the complement
    /// without them.
    excluded: Set32,
    current_pathkey_scores: DashMap<Set32, f32>, // Current base scores to update base_scores
}
impl Scorecast {
    pub fn new(target_num_keys: usize, excluded: Set32) -> Self {
        Self {
            partial_estimates_target_num_keys: HashMap::new(),
            pathkey_scores_by_layer: vec![],
            target_num_keys,
            excluded,
            current_pathkey_scores: DashMap::new(),
        }
    }

    /// The letters this scorecast builds estimates over.
    const fn letters(&self) -> Set32 {
        ALPHABET_SET32.difference(self.excluded)
    }

    pub fn save(&self, path: &str) {
        let path = Path::new(path);
        // Before the temp file, which goes in the same directory
        std::fs::create_dir_all(path.parent().unwrap())
            .expect("Unable to create scorecasts directory");
        let file = tempfile::Builder::new()
            .tempfile_in(path.parent().unwrap())
            .expect("Unable to create temp file");
        let mut writer = BufWriter::new(&file);
        let data = ScorecastEncodeable::from_scorecast(self);
        bincode::encode_into_std_write(data, &mut writer, config::standard()).unwrap();
        file.as_file().sync_all().expect("Unable to sync temp file");
        rename(file.path(), path).expect("Unable to rename temp file to scorecast file");
    }

    pub fn read(path: &str) -> Result<Scorecast, std::io::Error> {
        let file = File::open(path)?;
        let mut reader = BufReader::new(file);
        let data: ScorecastEncodeable =
            bincode::decode_from_std_read(&mut reader, config::standard()).unwrap();
        Ok(data.convert_to_scorecast())
    }

    /// Excluded letters in `key` are turned off before recording.
    pub fn update_current_base_scores(&self, key: Set32, score: f32) {
        debug_assert_ne!(
            key,
            Set32::EMPTY,
            "Key for current base scores cannot be empty"
        );
        let key = key.difference(self.excluded);
        // 0 or 1 letters have no conditionals, and the single-letter padding already adds them at 0
        if key.count_ones() < 2 {
            return;
        }
        self.current_pathkey_scores
            .entry(key)
            .and_modify(|existing_score| {
                *existing_score = existing_score.min(score);
            })
            .or_insert(score);
    }

    pub fn get_score_target_num_keys(&self, keys: Set32) -> Option<f32> {
        let other = self.unused_letters(keys);
        let res = self.partial_estimates_target_num_keys.get(&other).copied();
        res
    }

    /// The letters `get_score_target_num_keys(keys)` covers: the ones not in `keys`, without the excluded letters
    pub fn unused_letters(&self, keys: Set32) -> Set32 {
        self.letters().difference(keys)
    }

    /// How many keys the estimates cover the unused letters with, or None before the first `update`
    pub fn keys_to_place(&self) -> Option<usize> {
        (!self.pathkey_scores_by_layer.is_empty())
            .then(|| self.target_num_keys - self.pathkey_scores_by_layer.len())
    }

    /// Bytes of one dense table in `update`: one f32 per set of letters up to the highest one this scorecast covers
    pub fn dense_table_bytes(&self) -> u64 {
        let highest = self.letters().max_item().map_or(0, |highest| highest + 1);
        (std::mem::size_of::<f32>() as u64) << highest
    }

    /// `parallel` runs the estimate DFS on its own thread pool. Pass false when the caller already runs
    /// scorecasts in parallel (`AISBigrams`): a pool per update only adds 512 MB tables to allocate and merge.
    /// The caller logs the returned times. With `parallel` false this logs nothing, so hundreds of updates running
    /// at once give one line each.
    ///
    /// `can_drop` must be true unless every recorded value is at least the value recorded for the same letters minus
    /// one, as score + AIS in the main scorecast isn't. With it, the estimates cover every combination of pieces that
    /// each have at least as many letters as keys, whatever the values. It costs one more dense table per DFS round.
    pub fn update(&mut self, threshold: f32, parallel: bool, can_drop: bool) -> UpdateTimes {
        let start = Instant::now();
        let mut times = UpdateTimes {
            recorded: self.current_pathkey_scores.len(),
            ..Default::default()
        };
        self.update_pathkey_scores_by_layer();
        times.pad = start.elapsed();
        assert!(self.pathkey_scores_by_layer.len() < self.target_num_keys);
        self.partial_estimates_target_num_keys = self.generate_partial_estimates(
            threshold,
            self.target_num_keys - self.pathkey_scores_by_layer.len(),
            parallel,
            can_drop,
            &mut times,
        );
        times.estimates = self.partial_estimates_target_num_keys.len();
        times.total = start.elapsed();
        times
    }

    fn update_pathkey_scores_by_layer(&mut self) {
        let mut current_base_scores_hm: HashMap<Set32, f32> = self
            .current_pathkey_scores
            .iter()
            .map(|item| (*item.key(), *item.value()))
            .collect();

        Scorecast::add_single_letters_to_base_score(
            &self.pathkey_scores_by_layer,
            self.pathkey_scores_by_layer.len(),
            &mut current_base_scores_hm,
            self.letters(),
        );

        self.pathkey_scores_by_layer.push(current_base_scores_hm);
        self.current_pathkey_scores.clear();
    }

    pub fn generate_partial_estimates(
        &mut self,
        threshold: f32,
        target_num_keys: usize,
        parallel: bool,
        can_drop: bool,
        times: &mut UpdateTimes,
    ) -> HashMap<Set32, f32> {
        Self::build_hm_par_from_base_scores(
            &self.pathkey_scores_by_layer,
            target_num_keys,
            threshold,
            self.letters(),
            parallel,
            can_drop,
            times,
        )
    }
    // Take previous base_scores and union them with single letters such that the number of keys they represent equals the base score we are trying to add.
    // We have to do this because we don't use single letters in our solution tree.
    // Todo we can make indexes of keys that don't contain certain single letters and use them to speed this up. Probably not needed though.
    fn add_single_letters_to_base_score(
        pathkey_scores_by_layer: &[HashMap<Set32, f32>],
        current_pathkey_score_target_layer_idx: usize,
        current_pathkey_scores: &mut HashMap<Set32, f32>,
        letters: Set32,
    ) {
        assert!(current_pathkey_score_target_layer_idx == pathkey_scores_by_layer.len());
        if current_pathkey_score_target_layer_idx == 0 {
            for key in letters.subsets_of_size(1 as u32) {
                assert_eq!(current_pathkey_scores.contains_key(&key), false);
                current_pathkey_scores.insert(key, 0.0);
            }
            return;
        }
        let prev_layer = &pathkey_scores_by_layer[current_pathkey_score_target_layer_idx - 1];
        for letter in letters.subsets_of_size(1) {
            for (&key, &value) in prev_layer.iter() {
                if !key.intersect(letter).is_empty() {
                    continue;
                }
                let new_key = key.union(letter);
                current_pathkey_scores
                    .entry(new_key)
                    .and_modify(|existing_score| {
                        *existing_score = existing_score.min(value);
                    })
                    .or_insert(value);
            }
        }
    }

    fn build_hm_par_from_base_scores(
        pathkey_scores_by_layer: &[HashMap<Set32, f32>],
        target_layer_count: usize,
        threshold: f32,
        letters: Set32,
        parallel: bool,
        can_drop: bool,
        times: &mut UpdateTimes,
    ) -> HashMap<Set32, f32> {
        /// Records `node_solution` combined with each candidate in `visited_vecs[depth]` that shares no letter with it
        /// and fits under the threshold, then does the same for its children: it plus one letter later than all of
        /// its letters.
        ///
        /// `visited_vecs[depth]` is sorted cheapest first and only holds what the sets before this one passed on.
        /// With `min_after` (`can_drop`), a set passes on every candidate a set after it can still use, and the
        /// walk also goes through sets with no value to reach later sets that have one.
        fn dfs(
            node_solution: Set32,
            nodes_solution: &[f32],
            min_after: Option<&[f32]>,
            depth: usize,
            visited_vecs: &mut [Vec<(Set32, f32)>],
            result: &mut Vec<f32>,
            threshold: f32,
        ) {
            let next_depth = depth + 1;
            let (first, second) = visited_vecs.split_at_mut(next_depth);
            let visited: &Vec<(Set32, f32)> = &first[depth];
            let new_visited = &mut second[0];
            let mut node_children = Vec::new();
            let node_score = nodes_solution[node_solution.0 as usize];
            let range = 0..node_solution
                .min_item()
                .unwrap_or(nodes_solution.len().trailing_zeros());
            for i in range {
                let child = node_solution.add(i);
                let has_value = !nodes_solution[child.0 as usize].is_nan();
                // A set over the threshold is missing from the previous round's result, but a set after it can be
                // under it when values drop
                let leads_to_value = min_after.is_some_and(|m| m[child.0 as usize].is_finite());
                if has_value || leads_to_value {
                    node_children.push(child);
                }
            }
            let record_end = visited.partition_point(|&(_, value)| node_score + value <= threshold);
            // Candidates are passed on up to `push_end`: the ones a set after this one can still use
            let push_end = if node_children.is_empty() {
                0
            } else {
                match min_after {
                    Some(min_after) => {
                        let lowest_after = min_after[node_solution.0 as usize];
                        visited.partition_point(|&(_, value)| lowest_after + value <= threshold)
                    }
                    // Not can_drop: the sets after this one cost at least as much as it does
                    None if !node_score.is_nan() => record_end,
                    // A starter with no value has nothing to cut by
                    None => visited.len(),
                }
            };
            let both = record_end.min(push_end);

            let mut record = |key: Set32, value: f32| {
                let union = node_solution.union(key);
                let sum = node_score + value;
                let u = result[union.0 as usize];
                if u.is_nan() || u > sum {
                    result[union.0 as usize] = sum;
                }
            };
            new_visited.clear();
            for &(key, value) in &visited[..both] {
                if node_solution.intersect(key).is_empty() {
                    record(key, value);
                    new_visited.push((key, value));
                }
            }
            // At most one of these two has entries
            for &(key, value) in &visited[both..record_end] {
                if node_solution.intersect(key).is_empty() {
                    record(key, value);
                }
            }
            for &(key, value) in &visited[both..push_end] {
                if node_solution.intersect(key).is_empty() {
                    new_visited.push((key, value));
                }
            }

            // The sets after this one only combine with what it passed on
            if new_visited.is_empty() {
                return;
            }
            for child in node_children {
                dfs(
                    child,
                    nodes_solution,
                    min_after,
                    next_depth,
                    visited_vecs,
                    result,
                    threshold,
                );
            }
        }
        /// Runs `dfs` from each of `starters` into one fresh table
        fn search(
            starters: impl Iterator<Item = Set32>,
            nodes_solution: &[f32],
            min_after: Option<&[f32]>,
            layer_to_compare: &[(Set32, f32)],
            max_depth: usize,
            threshold: f32,
        ) -> Vec<f32> {
            let mut result = vec![f32::NAN; nodes_solution.len()];
            let mut visited_vecs = vec![Vec::new(); max_depth];
            visited_vecs[0] = layer_to_compare.to_vec();
            for starter in starters {
                dfs(
                    starter,
                    nodes_solution,
                    min_after,
                    0,
                    &mut visited_vecs,
                    &mut result,
                    threshold,
                );
            }
            result
        }
        let prep_start = Instant::now();
        // Every set in the tables is in `letters`, so the dense tables only go up to its highest letter. In the
        // solver, the main scorecast and the AIS bigram scorecasts both have `a`, the highest bit, so their tables
        // cover every set of the alphabet. Tests use letters at the end of the alphabet to keep them small.
        let table_len = 1usize << letters.max_item().map_or(0, |highest| highest + 1);
        let mut result = vec![f32::NAN; table_len];
        let mut pathkey_scores_by_layer_sorted: Vec<Vec<(Set32, f32)>> = Vec::new();
        for map in pathkey_scores_by_layer {
            let mut next = Vec::with_capacity(map.len());
            for (&key, &value) in map.iter() {
                next.push((key, value));
            }
            next.sort_by(|a, b| a.1.partial_cmp(&b.1).unwrap());
            pathkey_scores_by_layer_sorted.push(next);
        }
        times.prep = prep_start.elapsed();

        let max_depth = NUM_LETTERS + 1;
        let mut total_layers_added = 0;
        let mut result_empty = true;
        let mut layers_remaining = target_layer_count;

        while layers_remaining > 0 {
            let layers_to_subtract = min(layers_remaining, pathkey_scores_by_layer_sorted.len());
            let layer_to_compare = &pathkey_scores_by_layer_sorted[layers_to_subtract - 1];
            if result_empty {
                for (key, val) in layer_to_compare {
                    result[key.0 as usize] = *val;
                }
                result_empty = false;
                layers_remaining -= layers_to_subtract;
                total_layers_added += layers_to_subtract;
                continue;
            }
            let round_start = Instant::now();
            // Sets with excluded letters are never recorded, so starting from them finds nothing
            let starters = letters.subsets_of_size(total_layers_added as u32);
            // Before the thread count, so the available memory already leaves this table out
            let min_after = can_drop.then(|| {
                let start = Instant::now();
                let table = min_after_table(&result);
                times.min_after += start.elapsed();
                table
            });
            let min_after = min_after.as_deref();

            result = if parallel {
                let starters: Vec<Set32> = starters.collect();
                let thread_count = scorecast_thread_count(pathkey_scores_by_layer.len());
                let pool = rayon::ThreadPoolBuilder::new()
                    .num_threads(thread_count)
                    .build()
                    .unwrap();
                pool.install(|| {
                    // One table per thread, each searching every thread_count-th starter. A rayon fold would
                    // make a table per split instead, hundreds per step.
                    (0..thread_count)
                        .into_par_iter()
                        .map(|chunk| {
                            search(
                                starters.iter().copied().skip(chunk).step_by(thread_count),
                                &result,
                                min_after,
                                layer_to_compare,
                                max_depth,
                                threshold,
                            )
                        })
                        .reduce_with(|mut acc, thread_result| {
                            // Merge results by taking minimum values (excluding NaN)
                            for (acc_val, thread_val) in acc.iter_mut().zip(thread_result.iter()) {
                                if !thread_val.is_nan() {
                                    if acc_val.is_nan() || *thread_val < *acc_val {
                                        *acc_val = *thread_val;
                                    }
                                }
                            }
                            acc
                        })
                        .unwrap()
                })
            } else {
                search(
                    starters,
                    &result,
                    min_after,
                    layer_to_compare,
                    max_depth,
                    threshold,
                )
            };
            layers_remaining -= layers_to_subtract;
            total_layers_added += layers_to_subtract;
            times.dfs.push(round_start.elapsed());
            // Only the main scorecast logs each round: the AIS bigram scorecasts run hundreds at once
            if parallel {
                debug!(
                    round = times.dfs.len(),
                    layers_remaining,
                    total_layers_added,
                    elapsed = ?round_start.elapsed(),
                    "Scorecast DFS round done"
                );
            }
        }

        let collect_start = Instant::now();
        let estimates = result
            .into_iter()
            .enumerate()
            .filter_map(|(i, v)| {
                if !v.is_nan() {
                    Some((Set32(i as u32), v))
                } else {
                    None
                }
            })
            .collect();
        times.collect = collect_start.elapsed();
        estimates
    }
}

mod tests {
    #![allow(unused_imports)]
    use core::assert_eq;

    use crate::scorecast::scorecast_old::ScorecastOld;

    use super::*;

    #[cfg(test)]
    // RUSTFLAGS="-Awarnings" cargo test --release test_vector_vs_hashmap_performance -- --nocapture
    #[test]
    fn test_vector_vs_hashmap_performance() {
        use std::collections::HashMap;
        use std::io::BufReader;
        use std::time::Instant;

        // Create test data: some random Set32 values
        let test_size = 100_000_000;
        let mut test_keys = Vec::with_capacity(test_size);

        for _ in 0..test_size {
            let random_value = Set32(rand::random::<u32>() % (1 << NUM_LETTERS));
            test_keys.push(random_value);
        }

        // Test vector insertion
        let start = Instant::now();
        let mut vec_storage = vec![f32::INFINITY; 1 << NUM_LETTERS];
        for key in &test_keys {
            vec_storage[key.0 as usize] = 1.0;
        }
        let vec_insert_time = start.elapsed();

        // Test hashmap insertion
        let start = Instant::now();
        let mut map_storage = HashMap::with_capacity(test_size);
        for key in &test_keys {
            map_storage.insert(*key, 1.0);
        }
        let map_insert_time = start.elapsed();

        // Test vector retrieval
        let start = Instant::now();
        let mut vec_sum = 0.0;
        for key in &test_keys {
            vec_sum += vec_storage[key.0 as usize];
        }
        let vec_retrieval_time = start.elapsed();

        // Test hashmap retrieval
        let start = Instant::now();
        let mut map_sum = 0.0;
        for key in &test_keys {
            if let Some(val) = map_storage.get(key) {
                map_sum += *val;
            }
        }
        let map_retrieval_time = start.elapsed();

        println!(
            "Vector size: {} elements, HashMap size: {} elements",
            vec_storage.len(),
            map_storage.len()
        );
        println!(
            "Insertion times - Vector: {:?}, HashMap: {:?}, Ratio: {:.2}x",
            vec_insert_time,
            map_insert_time,
            map_insert_time.as_nanos() as f64 / vec_insert_time.as_nanos() as f64
        );
        println!(
            "Retrieval times - Vector: {:?}, HashMap: {:?}, Ratio: {:.2}x",
            vec_retrieval_time,
            map_retrieval_time,
            map_retrieval_time.as_nanos() as f64 / vec_retrieval_time.as_nanos() as f64
        );

        assert_eq!(vec_sum, map_sum);
    }

    // cargo test --release --lib scorecast::scorecast::tests::excluded
    #[test]
    fn excluded_letters_are_turned_off_on_write() {
        let scorecast = Scorecast::new(10, crate::create_set32_str!("z'"));
        scorecast.update_current_base_scores(crate::create_set32_str!("abz"), 1.0);
        scorecast.update_current_base_scores(crate::create_set32_str!("ab"), 2.0);
        scorecast.update_current_base_scores(crate::create_set32_str!("cd'"), 3.0);
        // Only "a" is left, which the singleton padding already covers
        scorecast.update_current_base_scores(crate::create_set32_str!("az"), 0.5);

        let recorded = ScorecastEncodeable::from_scorecast(&scorecast).current_pathkey_scores;
        assert_eq!(recorded.len(), 2);
        assert_eq!(recorded.get(&crate::create_set32_str!("ab")), Some(&1.0));
        assert_eq!(recorded.get(&crate::create_set32_str!("cd")), Some(&3.0));
    }

    #[test]
    fn excluded_letters_are_dropped_from_lookup() {
        let mut scorecast = Scorecast::new(10, crate::create_set32_str!("z'"));
        let placed = crate::create_set32_str!("abc");
        let complement = ALPHABET_SET32.difference(placed);
        scorecast
            .partial_estimates_target_num_keys
            .insert(complement.difference(crate::create_set32_str!("z'")), 4.0);
        // Decoy: the complement with the excluded letters still in it
        scorecast
            .partial_estimates_target_num_keys
            .insert(complement, 99.0);

        assert_eq!(scorecast.get_score_target_num_keys(placed), Some(4.0));
        // Placing an excluded letter changes nothing
        assert_eq!(
            scorecast.get_score_target_num_keys(placed.union(crate::create_set32_str!("z"))),
            Some(4.0)
        );
    }

    // The estimate tests below use letters at the end of the alphabet, which have the lowest bits, so their dense
    // tables have 2^(highest bit + 1) entries instead of 2^27. u-z gives 128.
    // cargo test --release --lib -- estimate_dfs missing_estimate

    /// u to z, standing in for a to f: the same alphabet order
    #[cfg(test)]
    const SIX_LETTERS: &str = "uvwxyz";

    /// The single letters of `letters` at 0, plus `entries`
    #[cfg(test)]
    fn singletons_plus(letters: &str, entries: &[(&str, f32)]) -> HashMap<Set32, f32> {
        let mut table: HashMap<Set32, f32> = crate::create_set32_str!(letters)
            .subsets_of_size(1)
            .map(|s| (s, 0.0))
            .collect();
        for &(key, value) in entries {
            table.insert(crate::create_set32_str!(key), value);
        }
        table
    }

    // set_full_estimate prunes a node with no estimate, which relies on this
    #[test]
    fn missing_estimate_means_every_cover_is_over_threshold() {
        let table = singletons_plus("uvwx", &[("uv", 0.6), ("wx", 0.6)]);
        let estimates = Scorecast::build_hm_par_from_base_scores(
            &[table],
            2,
            1.0,
            crate::create_set32_str!("uvwx"),
            false,
            // can_drop, as in the main scorecast
            true,
            &mut UpdateTimes::default(),
        );
        // uv + wx = 1.2 is the only 2-key cover of uvwx
        assert_eq!(estimates.get(&crate::create_set32_str!("uvwx")), None);
        // uv + w = 0.6 is under
        assert_eq!(estimates.get(&crate::create_set32_str!("uvw")), Some(&0.6));
    }

    #[test]
    fn estimate_dfs_min_after_is_the_lowest_later_value() {
        let set = |letters: &str| crate::create_set32_str!(letters).0 as usize;
        let highest = crate::create_set32_str!(SIX_LETTERS).max_item().unwrap();
        let mut values = vec![f32::NAN; 1 << (highest + 1)];
        for (letters, value) in [
            ("uvwx", 10.0),
            ("uvwxy", 5.0),
            ("uvwxz", 12.0),
            ("uvwxyz", 8.0),
        ] {
            values[set(letters)] = value;
        }
        let min_after = min_after_table(&values);
        assert_eq!(min_after[set("uvwx")], 5.0);
        assert_eq!(min_after[set("uvwxy")], 8.0);
        assert_eq!(min_after[set("uvwxz")], f32::INFINITY);
        assert_eq!(min_after[set("uvwxyz")], f32::INFINITY);
        // Through sets with no value
        assert_eq!(min_after[set("uv")], 5.0);
        // Only later letters are added: uvwx has u, which comes before v
        assert_eq!(min_after[set("vwx")], f32::INFINITY);
    }

    #[test]
    fn estimate_dfs_finds_cover_after_a_value_drops() {
        // uvw is cheaper than uv, which the DFS visits just before it, and xyz is cheaper than xy
        let table = singletons_plus(
            SIX_LETTERS,
            &[
                ("uv", 0.95),
                ("uvw", 0.1),
                ("xy", 0.95),
                ("xyz", 0.1),
                ("uvwx", 0.97),
                ("uvwxy", 0.97),
            ],
        );
        let estimates = Scorecast::build_hm_par_from_base_scores(
            &[table],
            2,
            1.0,
            crate::create_set32_str!(SIX_LETTERS),
            false,
            // can_drop
            true,
            &mut UpdateTimes::default(),
        );
        // uvw + xyz. Cutting what uv passes on at its own value (0.95) leaves only uvwxy + z = 0.97.
        assert_eq!(
            estimates.get(&crate::create_set32_str!("uvwxyz")),
            Some(&(0.1 + 0.1))
        );
    }

    #[test]
    fn estimate_dfs_keeps_a_sum_equal_to_the_threshold() {
        // Exact in binary, so uvw + xyz is exactly 1.0. Reaching it needs uv to pass xyz on at 0.25 + 0.75 = 1.0, and
        // xy to pass uvw on at 0.75 + 0.25 = 1.0, so a test that drops a sum equal to the threshold loses it.
        let table = singletons_plus(
            SIX_LETTERS,
            &[("uv", 0.875), ("uvw", 0.25), ("xy", 0.875), ("xyz", 0.75)],
        );
        // uvw + xyz is the only 2-key cover of uvwxyz. With the threshold one f32 step below 1.0 it is dropped.
        let just_below = f32::from_bits(1.0f32.to_bits() - 1);
        for (threshold, expected) in [(1.0, Some(1.0)), (just_below, None)] {
            let estimates = Scorecast::build_hm_par_from_base_scores(
                &[table.clone()],
                2,
                threshold,
                crate::create_set32_str!(SIX_LETTERS),
                false,
                // can_drop
                true,
                &mut UpdateTimes::default(),
            );
            assert_eq!(
                estimates.get(&crate::create_set32_str!("uvwxyz")).copied(),
                expected,
                "threshold {threshold}"
            );
        }
    }

    /// What `build_hm_par_from_base_scores` computes, by trying every pair of sets. The first round copies the table
    /// for the most keys. Each later round adds a set from a table that shares no letter, when the sum is at most the
    /// threshold.
    #[cfg(test)]
    fn brute_force_estimates(
        tables: &[HashMap<Set32, f32>],
        target_layer_count: usize,
        threshold: f32,
    ) -> HashMap<Set32, f32> {
        let mut layers_remaining = target_layer_count;
        let mut result: Option<HashMap<Set32, f32>> = None;
        while layers_remaining > 0 {
            let take = layers_remaining.min(tables.len());
            let table = &tables[take - 1];
            result = Some(match result {
                None => table.clone(),
                Some(prev) => {
                    let mut next: HashMap<Set32, f32> = HashMap::new();
                    for (&a, &a_value) in &prev {
                        for (&b, &b_value) in table {
                            let sum = a_value + b_value;
                            if a.intersect(b).is_empty() && sum <= threshold {
                                next.entry(a.union(b))
                                    .and_modify(|v| *v = v.min(sum))
                                    .or_insert(sum);
                            }
                        }
                    }
                    next
                }
            });
            layers_remaining -= take;
        }
        result.unwrap()
    }

    /// xorshift64, so the random tables are the same on every run. Returns a value in [0, 1).
    #[cfg(test)]
    fn next_random(state: &mut u64) -> f32 {
        *state ^= *state << 13;
        *state ^= *state >> 7;
        *state ^= *state << 17;
        (*state >> 40) as f32 / (1u64 << 24) as f32
    }

    /// Tables over `letters` for 1 to `num_tables` keys, where table i holds sets of at least i + 1 letters.
    /// With `additive`, every such set is in, worth the sum of its letters' weights, so adding a letter never lowers a
    /// value. Otherwise each set is in with chance 1/2 at a random value, so adding a letter can lower one.
    #[cfg(test)]
    fn random_tables(
        state: &mut u64,
        letters: Set32,
        num_tables: usize,
        additive: bool,
    ) -> Vec<HashMap<Set32, f32>> {
        let weights: Vec<f32> = (0..NUM_LETTERS)
            .map(|_| 0.12 * next_random(state))
            .collect();
        (0..num_tables)
            .map(|i| {
                let mut table = HashMap::new();
                for size in (i as u32 + 1)..=letters.count_ones() {
                    for set in letters.subsets_of_size(size) {
                        if additive {
                            let value = set.into_iter().map(|l| weights[l as usize]).sum();
                            table.insert(set, value);
                        } else if next_random(state) < 0.5 {
                            table.insert(set, size as f32 * 0.2 * next_random(state));
                        }
                    }
                }
                table
            })
            .collect()
    }

    /// Panics with up to 5 sets whose estimates differ
    #[cfg(test)]
    fn assert_same_estimates(
        actual: &HashMap<Set32, f32>,
        expected: &HashMap<Set32, f32>,
        context: &str,
    ) {
        let mut sets: Vec<Set32> = actual.keys().chain(expected.keys()).copied().collect();
        sets.sort_unstable_by_key(|set| set.0);
        sets.dedup();
        let wrong: Vec<String> = sets
            .iter()
            .filter(|set| actual.get(set) != expected.get(set))
            .take(5)
            .map(|&set| {
                format!(
                    "{}: {:?} vs brute force {:?}",
                    crate::util::set32_to_string(set),
                    actual.get(&set),
                    expected.get(&set)
                )
            })
            .collect();
        assert!(wrong.is_empty(), "{context}: {wrong:?}");
    }

    #[test]
    fn estimate_dfs_matches_brute_force() {
        // 8 letters at the end of the alphabet: the dense tables have 2^9 entries
        let letters = crate::create_set32_str!("stuvwxyz");
        let threshold = 1.0;
        let mut state = 0x9E3779B97F4A7C15;
        let mut never_drop_wrong = 0;
        // (tables, keys to cover, additive). With 2 tables and 5 keys the rounds are 2 + 2 + 1: the second round
        // compares a table with itself, the third walks the second round's result.
        for (num_tables, target, additive) in [
            (1, 3, true),
            (2, 5, true),
            (1, 3, false),
            (2, 4, false),
            (2, 5, false),
            (3, 4, false),
        ] {
            let tables = random_tables(&mut state, letters, num_tables, additive);
            let expected = brute_force_estimates(&tables, target, threshold);
            let build = |can_drop| {
                Scorecast::build_hm_par_from_base_scores(
                    &tables,
                    target,
                    threshold,
                    letters,
                    false,
                    can_drop,
                    &mut UpdateTimes::default(),
                )
            };
            let context = format!("{num_tables} tables, {target} keys, additive {additive}");
            assert_same_estimates(&build(true), &expected, &format!("can_drop, {context}"));
            let never_drop = build(false);
            if additive {
                assert_same_estimates(&never_drop, &expected, &format!("!can_drop, {context}"));
            } else if never_drop != expected {
                never_drop_wrong += 1;
            }
        }
        // The random tables have to hit what can_drop is for, or this only tests values that never drop
        assert!(
            never_drop_wrong > 0,
            "!can_drop matched brute force on every table whose values can drop"
        );
    }

    #[test]
    fn excluded_letters_are_not_padded_in() {
        let excluded = crate::create_set32_str!("z'");
        let mut scorecast = Scorecast::new(10, excluded);
        scorecast.update_current_base_scores(crate::create_set32_str!("abz"), 1.0);
        scorecast.update_pathkey_scores_by_layer();
        scorecast.update_current_base_scores(crate::create_set32_str!("cde"), 2.0);
        scorecast.update_pathkey_scores_by_layer();

        // Layer 0: "ab" plus the 25 non-excluded singletons
        assert_eq!(scorecast.pathkey_scores_by_layer[0].len(), 26);
        for layer in &scorecast.pathkey_scores_by_layer {
            assert!(layer.keys().all(|key| key.intersect(excluded).is_empty()));
        }
        // Layer 1 still pads the previous layer with allowed letters
        assert_eq!(
            scorecast.pathkey_scores_by_layer[1].get(&crate::create_set32_str!("abc")),
            Some(&1.0)
        );
    }
}
