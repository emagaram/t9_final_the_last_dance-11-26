use std::{
    cmp::Reverse,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Mutex,
    },
    time::Instant,
};

use bincode::config;
use tracing::{info, span, Level};

use crate::{
    general::set32::Set32,
    scorecast::{ais_bigrams::AISBigrams, scorecast::Scorecast},
    settings::READ_BATCH_SIZE,
    solver::{
        pending_marks::{LayerChunks, MarksStats, PendingMarks},
        pipeline::run_pipeline,
        set_full_estimate::log_ais_share,
    },
};

/// Same result as `set_full_estimate`: every node gets `is_valid_set`, and `is_valid` if score + AIS + scorecast
/// estimate < threshold or a valid same-layer parent (one more letter on a key) needs it. A node with no estimate,
/// or one the AIS rules out (`AISBigrams::get_path_score` is None), is invalid unless a parent needs it.
///
/// Instead of reading its parents, each valid node marks its children (one letter fewer). Layouts run parents
/// first, so a chunk's marks are all in before it's evaluated. Marks wait in memory until then, unless the ones
/// that can be flushed go over `cap_bytes`.
pub fn set_full_estimate2(
    scorecast: &Scorecast,
    ais_bigrams: &AISBigrams,
    layouts_to_eval: &Vec<Vec<usize>>,
    directory: &str,
    threshold: f32,
    cap_bytes: usize,
) -> MarksStats {
    let span_set_full_estimate = span!(
        Level::INFO,
        "set_full_estimate2",
        layouts_to_eval = ?layouts_to_eval
    );
    let _enter_full_estimate = span_set_full_estimate.enter();
    let mut layouts = layouts_to_eval.clone();
    layouts.sort_by_key(|layout| Reverse(layout.iter().sum::<usize>()));
    let chunks = LayerChunks::load(directory, layouts);
    let mut marks = PendingMarks::new(&chunks, cap_bytes);
    // Sum of 100 * AIS / (score + AIS + scorecast estimate) and how many nodes it covers, over the nodes no parent
    // marked that have an estimate, and how many of those the AIS ruled out
    let ais_share = Mutex::new((0.0f64, 0usize, 0usize));

    for current in 0..chunks.layouts.len() {
        let start = Instant::now();
        marks.start_layout(current);
        let file = chunks.open(current);
        let mut combo_sets: Vec<Set32> = chunks.metadata[current].items.keys().copied().collect();
        combo_sets.sort_unstable();
        let nodes_seen = AtomicUsize::new(0);
        let nodes_valid = AtomicUsize::new(0);

        let stats = run_pipeline(
            combo_sets.chunks(READ_BATCH_SIZE),
            |batch| {
                batch
                    .iter()
                    .map(|&combo_set| (combo_set, chunks.read(&file, current, combo_set)))
                    .collect::<Vec<_>>()
            },
            |batch, write_sender| {
                marks.run_task(|| {
                    // Added to `ais_share` once per task, to keep the lock out of the node loop
                    let (mut share_sum, mut share_count, mut ruled_out) = (0.0, 0, 0);
                    for (combo_set, mut nodes) in batch {
                        let marked = marks.take(combo_set);
                        debug_assert_eq!(
                            nodes
                                .iter()
                                .filter(|node| marked.contains(&node.path.value))
                                .count(),
                            marked.len(),
                            "Marked node missing from its chunk"
                        );
                        for node in &mut nodes {
                            node.is_valid_set = true;
                            // Already valid if a parent marked it, here or in an earlier flush
                            if node.is_valid || marked.contains(&node.path.value) {
                                node.is_valid = true;
                            } else if let Some(estimate) =
                                // None: every way to put the unused letters on the keys left is over the
                                // threshold, so the node stays invalid
                                scorecast.get_score_target_num_keys(node.path.key_set)
                            {
                                // AIS: the node's own bigrams with the keys still to place. Neither its score
                                // nor the scorecast's pieces count those. None: a bigram's bounds put every
                                // layout with these keys over the threshold, so it stays invalid.
                                if let Some(ais) = ais_bigrams.get_path_score(&node.path) {
                                    let score = node.score + ais + estimate;
                                    // A node with no collisions, AIS or estimate is 0 / 0, which says nothing
                                    // about AIS
                                    if score > 0.0 {
                                        share_sum += 100.0 * ais as f64 / score as f64;
                                        share_count += 1;
                                    }
                                    node.is_valid = score < threshold;
                                } else {
                                    ruled_out += 1;
                                }
                            }
                            if node.is_valid {
                                marks.mark_children(&node.path);
                                nodes_valid.fetch_add(1, Ordering::Relaxed);
                            }
                        }
                        nodes_seen.fetch_add(nodes.len(), Ordering::Relaxed);
                        let bytes = bincode::encode_to_vec(&nodes, config::standard())
                            .expect("Failed to encode nodes");
                        // Only fails if the writer panicked
                        write_sender.send((combo_set, bytes)).unwrap();
                    }
                    if share_count > 0 || ruled_out > 0 {
                        let mut share = ais_share.lock().unwrap();
                        share.0 += share_sum;
                        share.1 += share_count;
                        share.2 += ruled_out;
                    }
                })
            },
            |(combo_set, bytes)| chunks.write(&file, current, combo_set, &bytes),
        );

        info!(
            layout = ?chunks.layouts[current],
            nodes_seen = nodes_seen.load(Ordering::Relaxed),
            nodes_valid = nodes_valid.load(Ordering::Relaxed),
            marks = ?marks.stats(),
            elapsed = ?start.elapsed(),
            average_reader_channel_fullness = stats.calc_queue.avg_fullness(),
            average_writer_channel_fullness = stats.write_queue.avg_fullness(),
            "Finished set_full_estimate2 layout",
        );
    }
    debug_assert!(
        marks.is_empty(),
        "Marks left for chunks that were never evaluated"
    );
    log_ais_share(ais_share.into_inner().unwrap());
    marks.stats()
}

// cargo test --profile dev-opt --lib set_full_estimate2
#[cfg(test)]
pub(crate) mod tests {
    use std::{
        collections::BTreeMap,
        path::{Path, PathBuf},
    };

    use gxhash::{HashMap, HashMapExt};

    use super::*;
    use crate::{
        create_set32_str, create_set32s_vec,
        general::{key_path::KeyPath, partition_id::PartitionId},
        nodes::{
            standard_node::StandardNode,
            writer::{Task, WriterWorker},
        },
        settings::NUM_KEYS,
        solver::{pending_marks::child_marks, set_full_estimate::set_full_estimate},
        util::{compare_letters, ALPHABET_SET32},
    };

    const LETTERS: &str = "abcdefg";
    // [3,2] has two parent layouts, [2,2] one, and the first two none
    const LAYOUTS: [&[usize]; 4] = [&[4, 2], &[3, 3], &[3, 2], &[2, 2]];
    // Every 3-key layout of 9 letters: [3,3,2] and [3,2,2] have two parent layouts each
    const LAYOUTS_9: [&[usize]; 6] = [
        &[4, 3, 2],
        &[3, 3, 3],
        &[4, 2, 2],
        &[3, 3, 2],
        &[3, 2, 2],
        &[2, 2, 2],
    ];

    #[test]
    fn child_marks_shrink_keys_with_three_or_more_letters() {
        let id = |keys: &str| PartitionId::from_keys(&create_set32s_vec!(keys));

        let marks = child_marks(&KeyPath::from_set_path(create_set32s_vec!("abc,de")));
        // Removing a letter from "de" would leave the layer
        assert_eq!(marks.len(), 3);
        for (keys, combo_set) in [("bc,de", "bcde"), ("ac,de", "acde"), ("ab,de", "abde")] {
            assert!(marks.contains(&(3, create_set32_str!(combo_set), id(keys))));
        }

        let marks = child_marks(&KeyPath::from_set_path(create_set32s_vec!("abcd,ef")));
        assert_eq!(marks.len(), 4);
        assert!(marks.contains(&(4, create_set32_str!("acdef"), id("acd,ef"))));
    }

    /// Every way to split `letters` into keys with the lengths in `layout`
    fn partitions(letters: Set32, layout: &[usize]) -> Vec<Vec<Set32>> {
        let Some(lowest) = letters.into_iter().next() else {
            return vec![vec![]];
        };
        let rest = letters.remove(lowest);
        let mut result = Vec::new();
        for (i, &len) in layout.iter().enumerate() {
            // Keys of equal length would give the same partitions again
            if i > 0 && layout[i - 1] == len {
                continue;
            }
            let others: Vec<usize> = layout[..i]
                .iter()
                .chain(&layout[i + 1..])
                .copied()
                .collect();
            for mates in rest.subsets_of_size(len as u32 - 1) {
                for mut keys in partitions(rest.difference(mates), &others) {
                    keys.push(mates.add(lowest));
                    result.push(keys);
                }
            }
        }
        result
    }

    fn score(id: PartitionId) -> f32 {
        (id.0 % 1000) as f32 / 1000.0
    }

    /// Every partition of every combo set over `letters` for `layouts`, with a score derived from its ID
    pub(crate) fn write_layer(directory: &str, letters: &str, layouts: &[&[usize]]) {
        for &layout in layouts {
            let mut writer = WriterWorker::new(layout.to_vec());
            let num_letters = layout.iter().sum::<usize>() as u32;
            for combo_set in create_set32_str!(letters).subsets_of_size(num_letters) {
                let nodes: Vec<StandardNode> = partitions(combo_set, layout)
                    .into_iter()
                    .map(|mut keys| {
                        keys.sort_by(|a, b| compare_letters(*b, *a));
                        let mut node = StandardNode::pre_eval(KeyPath::from_set_path(keys));
                        node.score = score(node.path.value);
                        node
                    })
                    .collect();
                writer.process_task_pre_encoded(Task {
                    target_combo_set: combo_set,
                    nodes_pre_encoded: bincode::encode_to_vec(&nodes, config::standard()).unwrap(),
                    directory: directory.to_string(),
                });
            }
            writer.write_node_metadata(directory);
        }
    }

    /// (is_valid_set, is_valid) of every node
    fn read_flags(directory: &str, layouts: &[&[usize]]) -> HashMap<PartitionId, (bool, bool)> {
        let chunks = LayerChunks::load(directory, layouts.iter().map(|l| l.to_vec()).collect());
        let mut flags = HashMap::new();
        for layout in 0..chunks.layouts.len() {
            let file = chunks.open(layout);
            for &combo_set in chunks.metadata[layout].items.keys() {
                for node in chunks.read(&file, layout, combo_set) {
                    flags.insert(node.path.value, (node.is_valid_set, node.is_valid));
                }
            }
        }
        flags
    }

    /// Every node's score, sorted
    fn sorted_scores(directory: &str, layouts: &[&[usize]]) -> Vec<f32> {
        let chunks = LayerChunks::load(directory, layouts.iter().map(|l| l.to_vec()).collect());
        let mut scores: Vec<f32> = (0..chunks.layouts.len())
            .flat_map(|layout| {
                let file = chunks.open(layout);
                chunks.metadata[layout]
                    .items
                    .keys()
                    .flat_map(|&combo_set| chunks.read(&file, layout, combo_set))
                    .map(|node| node.score)
                    .collect::<Vec<_>>()
            })
            .collect();
        scores.sort_by(f32::total_cmp);
        scores
    }

    /// A threshold that only the lowest-scoring `pass` share of `scores` is under, so the tests work whatever
    /// scale `score` uses
    fn threshold_for(scores: &[f32], pass: f64) -> f32 {
        scores
            .get((scores.len() as f64 * pass) as usize)
            .copied()
            .unwrap_or(f32::INFINITY)
    }

    /// A scorecast with estimate 0 for every combo set of the layer, so only the scores and the parents decide
    fn zero_scorecast(directory: &str, layouts: &[&[usize]]) -> Scorecast {
        let mut scorecast = Scorecast::new(NUM_KEYS, Set32::EMPTY);
        let chunks = LayerChunks::load(directory, layouts.iter().map(|l| l.to_vec()).collect());
        for &combo_set in chunks.metadata.iter().flat_map(|m| m.items.keys()) {
            scorecast
                .partial_estimates_target_num_keys
                .insert(ALPHABET_SET32.difference(combo_set), 0.0);
        }
        scorecast
    }

    /// A scorecast with estimates (0 to `unit`) for two thirds of the layer's combo sets, so the scorecast term
    /// isn't always 0. The other third has none, so their nodes are invalid unless a parent needs them.
    fn filled_scorecast(directory: &str, layouts: &[&[usize]], unit: f32) -> Scorecast {
        let mut scorecast = Scorecast::new(NUM_KEYS, Set32::EMPTY);
        let chunks = LayerChunks::load(directory, layouts.iter().map(|l| l.to_vec()).collect());
        for &combo_set in chunks.metadata.iter().flat_map(|m| m.items.keys()) {
            if combo_set.0 % 3 != 0 {
                // Keyed by the letters not in the combo set, as get_score_target_num_keys looks them up
                scorecast.partial_estimates_target_num_keys.insert(
                    ALPHABET_SET32.difference(combo_set),
                    unit * (combo_set.0 % 5) as f32 / 4.0,
                );
            }
        }
        scorecast
    }

    /// AIS bounds (0 to `unit`) for most bigrams of each combo set, so partitions of the same letters get different
    /// AIS
    fn filled_ais(directory: &str, layouts: &[&[usize]], unit: f32) -> AISBigrams {
        let mut ais_bigrams = AISBigrams::new(NUM_KEYS, Set32::EMPTY);
        let chunks = LayerChunks::load(directory, layouts.iter().map(|l| l.to_vec()).collect());
        for &combo_set in chunks.metadata.iter().flat_map(|m| m.items.keys()) {
            for bigram in combo_set.subsets_of_size(2) {
                if (bigram.0 ^ combo_set.0) % 3 != 0 {
                    let score = unit * ((bigram.0 ^ combo_set.0) % 5) as f32 / 4.0;
                    ais_bigrams.insert_bigram_estimate(
                        bigram,
                        ALPHABET_SET32.difference(combo_set),
                        score,
                    );
                }
            }
        }
        ais_bigrams
    }

    /// Every file under `dir`, by path relative to it
    fn read_tree(dir: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
        let mut files = BTreeMap::new();
        let mut dirs = vec![dir.to_path_buf()];
        while let Some(current) = dirs.pop() {
            for entry in std::fs::read_dir(current).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    dirs.push(path);
                } else {
                    let bytes = std::fs::read(&path).unwrap();
                    files.insert(path.strip_prefix(dir).unwrap().to_path_buf(), bytes);
                }
            }
        }
        files
    }

    /// Panics unless `dir` holds exactly the files in `expected`, byte for byte
    fn assert_same_files(expected: &BTreeMap<PathBuf, Vec<u8>>, dir: &Path, context: &str) {
        let actual = read_tree(dir);
        assert_eq!(
            expected.keys().collect::<Vec<_>>(),
            actual.keys().collect::<Vec<_>>(),
            "{context}: different files"
        );
        let different: Vec<&PathBuf> = expected
            .iter()
            .filter(|(path, bytes)| actual[*path] != **bytes)
            .map(|(path, _)| path)
            .collect();
        assert!(different.is_empty(), "{context}: {different:?} differ");
    }

    /// Every node file and metadata file must come out byte for byte the same as from set_full_estimate, for every
    /// threshold, scorecast, AIS and cap
    #[test]
    fn byte_identical_to_set_full_estimate() {
        let mut capped_freezes = 0;
        for (letters, layout_list) in [(LETTERS, &LAYOUTS[..]), ("abcdefghi", &LAYOUTS_9[..])] {
            let layouts: Vec<Vec<usize>> = layout_list.iter().map(|l| l.to_vec()).collect();
            let template = tempfile::tempdir().unwrap();
            let template_dir = template.path().to_str().unwrap();
            write_layer(template_dir, letters, layout_list);
            let scores = sorted_scores(template_dir, layout_list);
            let median = threshold_for(&scores, 0.5);
            let no_ais = || AISBigrams::new(NUM_KEYS, Set32::EMPTY);
            // Updated for the layer of these layouts' nodes, so a bigram with no bound rules its node out
            let mut updated_ais = filled_ais(template_dir, layout_list, median / 8.0);
            updated_ais.mark_updated(layout_list[0].len() - 1);
            let estimates = [
                (zero_scorecast(template_dir, layout_list), no_ais()),
                (
                    filled_scorecast(template_dir, layout_list, median),
                    no_ais(),
                ),
                (
                    filled_scorecast(template_dir, layout_list, median),
                    filled_ais(template_dir, layout_list, median / 8.0),
                ),
                (
                    filled_scorecast(template_dir, layout_list, median),
                    updated_ais,
                ),
            ];

            for pass in [0.0, 0.1, 0.3, 0.7, 1.0] {
                let threshold = threshold_for(&scores, pass);
                for (s, (scorecast, ais_bigrams)) in estimates.iter().enumerate() {
                    let original = tempfile::tempdir().unwrap();
                    let original_dir = original.path().to_str().unwrap();
                    copy_dir(template.path(), original.path());
                    set_full_estimate(scorecast, ais_bigrams, &layouts, original_dir, threshold);
                    let expected = read_tree(original.path());

                    if pass == 0.3 && s == 0 {
                        // The data must exercise the marks: some nodes are only valid because of a parent,
                        // and some aren't valid at all
                        let flags = read_flags(original_dir, layout_list);
                        assert!(flags.values().all(|&(is_valid_set, _)| is_valid_set));
                        assert!(flags
                            .iter()
                            .any(|(&id, &(_, is_valid))| is_valid && score(id) >= threshold));
                        assert!(flags.values().any(|&(_, is_valid)| !is_valid));
                    }

                    // usize::MAX never flushes, 64 B flushes on almost every task, 4 KB now and then
                    for cap in [usize::MAX, 64, 4096] {
                        let context = format!("{letters}, pass {pass}, estimates {s}, cap {cap}");
                        let dir = tempfile::tempdir().unwrap();
                        copy_dir(template.path(), dir.path());
                        let directory = dir.path().to_str().unwrap();
                        let stats = set_full_estimate2(
                            scorecast,
                            ais_bigrams,
                            &layouts,
                            directory,
                            threshold,
                            cap,
                        );
                        assert_same_files(&expected, dir.path(), &context);
                        assert_eq!(stats.pending_bytes, 0, "{context}");
                        if cap == usize::MAX {
                            assert_eq!(stats.freezes, 0, "{context}");
                        } else {
                            capped_freezes += stats.freezes;
                        }
                    }
                }
            }
        }
        assert!(capped_freezes > 0, "No capped run flushed");
    }

    /// A node with no parent layout is valid exactly when it has a scorecast estimate, the AIS doesn't rule it out,
    /// and score + AIS + estimate is under the threshold, in both versions. The AIS (never updated), a missing
    /// estimate and a ruled-out node (AIS updated) each have to make some node invalid that would be valid without
    /// them, or this doesn't test them.
    #[test]
    fn nodes_without_parents_follow_the_estimate() {
        let template = tempfile::tempdir().unwrap();
        let template_dir = template.path().to_str().unwrap();
        write_layer(template_dir, LETTERS, &LAYOUTS);
        let layouts: Vec<Vec<usize>> = LAYOUTS.iter().map(|l| l.to_vec()).collect();
        let threshold = threshold_for(&sorted_scores(template_dir, &LAYOUTS), 0.5);
        let scorecast = filled_scorecast(template_dir, &LAYOUTS, threshold);

        // [4,2] and [3,3]
        let no_parents = &LAYOUTS[..2];
        let chunks = LayerChunks::load(
            template_dir,
            no_parents.iter().map(|l| l.to_vec()).collect(),
        );
        // Never updated, a bigram with no bound adds 0. Updated for layer 1 (these 2-key nodes), it rules the node
        // out: they leave at least 21 letters for 8 keys.
        for updated in [false, true] {
            let mut ais_bigrams = filled_ais(template_dir, &LAYOUTS, threshold / 8.0);
            if updated {
                ais_bigrams.mark_updated(1);
            }
            let mut expected = HashMap::new();
            let (mut invalid_from_ais, mut invalid_from_missing, mut invalid_from_ruled_out) =
                (0, 0, 0);
            for layout in 0..chunks.layouts.len() {
                let file = chunks.open(layout);
                for &combo_set in chunks.metadata[layout].items.keys() {
                    for node in chunks.read(&file, layout, combo_set) {
                        let ais = ais_bigrams.get_path_score(&node.path);
                        let is_valid = match (scorecast.get_score_target_num_keys(combo_set), ais) {
                            (Some(estimate), Some(ais)) => {
                                let is_valid = node.score + ais + estimate < threshold;
                                if !is_valid && node.score + estimate < threshold {
                                    invalid_from_ais += 1;
                                }
                                is_valid
                            }
                            (Some(estimate), None) => {
                                if node.score + estimate < threshold {
                                    invalid_from_ruled_out += 1;
                                }
                                false
                            }
                            (None, ais) => {
                                if node.score + ais.unwrap_or(0.0) < threshold {
                                    invalid_from_missing += 1;
                                }
                                false
                            }
                        };
                        expected.insert(node.path.value, (true, is_valid));
                    }
                }
            }
            let context = format!("AIS updated {updated}");
            // Updated, a node with a bigram that has no bound is ruled out first, and the rest happen to stay under
            if !updated {
                assert!(
                    invalid_from_ais > 0,
                    "{context}: the AIS made no node invalid"
                );
            }
            assert!(
                invalid_from_missing > 0,
                "{context}: a missing estimate made no node invalid"
            );
            assert_eq!(
                invalid_from_ruled_out > 0,
                updated,
                "{context}: nodes only invalid because the AIS ruled them out: {invalid_from_ruled_out}"
            );

            for version in [1, 2] {
                let dir = tempfile::tempdir().unwrap();
                copy_dir(template.path(), dir.path());
                let directory = dir.path().to_str().unwrap();
                if version == 1 {
                    set_full_estimate(&scorecast, &ais_bigrams, &layouts, directory, threshold);
                } else {
                    set_full_estimate2(
                        &scorecast,
                        &ais_bigrams,
                        &layouts,
                        directory,
                        threshold,
                        usize::MAX,
                    );
                }
                assert_eq!(
                    read_flags(directory, no_parents),
                    expected,
                    "{context}, set_full_estimate{}",
                    if version == 1 { "" } else { "2" }
                );
            }
        }
    }

    fn copy_dir(from: &Path, to: &Path) {
        std::fs::create_dir_all(to).unwrap();
        for entry in std::fs::read_dir(from).unwrap() {
            let entry = entry.unwrap();
            let to = to.join(entry.file_name());
            if entry.file_type().unwrap().is_dir() {
                copy_dir(&entry.path(), &to);
            } else {
                std::fs::copy(entry.path(), to).unwrap();
            }
        }
    }

    /// Times the original, set_full_estimate2, and set_full_estimate2 with a cap of a tenth of its peak, alternating
    /// so neither gets a warmer machine. The lowest-scoring `pass` share of nodes passes on score alone. Every run
    /// starts from a fresh copy of the same layer and must leave the same bytes on disk as the original's first run.
    fn compare_speed(letters: &str, layout_list: &[&[usize]], runs: usize, pass: f64) {
        let ais_bigrams = AISBigrams::new(NUM_KEYS, Set32::EMPTY);
        let layouts: Vec<Vec<usize>> = layout_list.iter().map(|l| l.to_vec()).collect();
        let template = tempfile::tempdir().unwrap();
        let template_dir = template.path().to_str().unwrap();
        write_layer(template_dir, letters, layout_list);
        let scorecast = zero_scorecast(template_dir, layout_list);
        let scores = sorted_scores(template_dir, layout_list);
        let threshold = threshold_for(&scores, pass);
        let passing = scores.partition_point(|&score| score < threshold);
        let chunks = LayerChunks::load(template_dir, layouts.clone());
        let num_chunks: usize = chunks.metadata.iter().map(|m| m.items.len()).sum();
        let num_bytes: usize = chunks
            .metadata
            .iter()
            .flat_map(|m| m.items.values())
            .map(|item| item.len_bytes)
            .sum();

        let mut expected = None;
        let mut valid = 0;
        let mut peak = 0;
        let mut capped_stats = None;
        let mut times = [Vec::new(), Vec::new(), Vec::new()];
        for run in 0..runs {
            for (version, version_times) in times.iter_mut().enumerate() {
                let dir = tempfile::tempdir().unwrap();
                copy_dir(template.path(), dir.path());
                let directory = dir.path().to_str().unwrap();
                let start = Instant::now();
                match version {
                    0 => {
                        set_full_estimate(&scorecast, &ais_bigrams, &layouts, directory, threshold)
                    }
                    1 => {
                        let stats = set_full_estimate2(
                            &scorecast,
                            &ais_bigrams,
                            &layouts,
                            directory,
                            threshold,
                            usize::MAX,
                        );
                        peak = stats.peak_bytes;
                    }
                    _ => {
                        let cap = peak / 10;
                        let stats = set_full_estimate2(
                            &scorecast,
                            &ais_bigrams,
                            &layouts,
                            directory,
                            threshold,
                            cap,
                        );
                        capped_stats = Some(stats);
                    }
                }
                version_times.push(start.elapsed());
                if let Some(expected) = &expected {
                    let context = format!("run {run}, version {version}");
                    assert_same_files(expected, dir.path(), &context);
                } else {
                    let flags = read_flags(directory, layout_list);
                    valid = flags.values().filter(|&&(_, is_valid)| is_valid).count();
                    expected = Some(read_tree(dir.path()));
                }
            }
        }

        println!(
            "{} letters, {} layouts: {} nodes in {} chunks, {:.1} MB. {} pass on score alone, {} valid in the end",
            letters.len(),
            layout_list.len(),
            scores.len(),
            num_chunks,
            num_bytes as f64 / 1e6,
            passing,
            valid,
        );
        let names = [
            "set_full_estimate".to_string(),
            "set_full_estimate2".to_string(),
            format!("set_full_estimate2, cap {:.2} MB", peak as f64 / 10.0 / 1e6),
        ];
        for (name, version_times) in names.iter().zip(times.iter_mut()) {
            version_times.sort();
            println!(
                "  {name:34} min {:>9.2?}  median {:>9.2?}",
                version_times[0],
                version_times[version_times.len() / 2]
            );
        }
        println!(
            "  peak pending marks {:.2} MB; capped run: {:?}\n",
            peak as f64 / 1e6,
            capped_stats.unwrap()
        );
    }

    // cargo test --release --lib speed_vs_set_full_estimate -- --ignored --nocapture
    #[test]
    #[ignore]
    fn speed_vs_set_full_estimate() {
        // Every 3-key layout of up to 10 letters
        let layouts: [&[usize]; 8] = [
            &[4, 4, 2],
            &[4, 3, 3],
            &[3, 3, 3],
            &[4, 3, 2],
            &[3, 3, 2],
            &[4, 2, 2],
            &[3, 2, 2],
            &[2, 2, 2],
        ];
        // 30%: most valid nodes depend on a parent's mark. 100%: every node is valid on its own.
        for pass in [0.3, 1.0] {
            compare_speed(LETTERS, &LAYOUTS, 10, pass);
            compare_speed("abcdefghijkl", &layouts, 3, pass);
        }
    }
}
