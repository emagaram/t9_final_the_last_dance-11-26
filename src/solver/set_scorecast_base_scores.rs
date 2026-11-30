use std::{
    fs::File,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Mutex,
    },
    time::Instant,
};

use tracing::{info, span, Level};

use crate::{
    general::set32::Set32,
    scorecast::{ais_bigrams::AISBigrams, scorecast::Scorecast},
    settings::READ_BATCH_SIZE,
    solver::{pending_marks::LayerChunks, pipeline::run_read_calc},
};

/// Records every node of `layouts` in `scorecast` as its score plus its AIS, under its letters, e.g. ABC LM as
/// Score(ABC LM) + AIS(ABC LM). Call after `AISBigrams::update_all` for the layer, so the AIS bounds are for the
/// keys still to be placed. A node the AIS rules out is skipped: no layout under the threshold has its keys, so it
/// can't be part of one's cover. After layer 0, also logs the average share of AIS in what was recorded,
/// 100 * AIS / (AIS + score) per node, and how many nodes were ruled out.
pub fn set_scorecast_base_scores(
    layer: usize,
    scorecast: &Scorecast,
    ais_bigrams: &AISBigrams,
    layouts: &[Vec<usize>],
    directory: &str,
) {
    let span_base_scores = span!(
        Level::INFO,
        "set_scorecast_base_scores",
        layer = layer,
        layouts = ?layouts
    );
    let _enter_base_scores = span_base_scores.enter();
    let start = Instant::now();
    let chunks = LayerChunks::load(directory, layouts.to_vec());
    let files: Vec<File> = (0..chunks.layouts.len())
        .map(|layout| chunks.open(layout))
        .collect();
    let combo_sets: Vec<Vec<Set32>> = chunks
        .metadata
        .iter()
        .map(|metadata| metadata.items.keys().copied().collect())
        .collect();
    // The scorecast keeps the minimum, so every layout goes through one pipeline, in any order
    let tasks = combo_sets.iter().enumerate().flat_map(|(layout, sets)| {
        sets.chunks(READ_BATCH_SIZE)
            .map(move |batch| (layout, batch))
    });
    let nodes_seen = AtomicUsize::new(0);
    // Sum of 100 * AIS / (AIS + score), how many nodes it covers, and how many nodes the AIS ruled out. Layer 0 has
    // no AIS bounds yet (`AISBigrams::update_all` skips it), so it is only tracked after.
    let ais_share = Mutex::new((0.0f64, 0usize, 0usize));

    let stats = run_read_calc(
        tasks,
        |(layout, batch)| {
            batch
                .iter()
                .map(|&combo_set| chunks.read(&files[layout], layout, combo_set))
                .collect::<Vec<_>>()
        },
        |batch| {
            // Added to `ais_share` once per batch, to keep the lock out of the node loop
            let (mut share_sum, mut share_count, mut ruled_out) = (0.0, 0, 0);
            for nodes in batch {
                for node in &nodes {
                    let Some(ais) = ais_bigrams.get_path_score(&node.path) else {
                        ruled_out += 1;
                        continue;
                    };
                    let score_with_ais = node.score + ais;
                    scorecast.update_current_base_scores(node.path.key_set, score_with_ais);
                    // A node with no collisions and no AIS is 0 / 0, which says nothing about AIS
                    if layer > 0 && score_with_ais > 0.0 {
                        share_sum += 100.0 * ais as f64 / score_with_ais as f64;
                        share_count += 1;
                    }
                }
                nodes_seen.fetch_add(nodes.len(), Ordering::Relaxed);
            }
            if share_count > 0 || ruled_out > 0 {
                let mut share = ais_share.lock().unwrap();
                share.0 += share_sum;
                share.1 += share_count;
                share.2 += ruled_out;
            }
        },
    );

    info!(
        nodes_seen = nodes_seen.load(Ordering::Relaxed),
        elapsed = ?start.elapsed(),
        average_reader_channel_fullness = stats.avg_fullness(),
        "Finished set_scorecast_base_scores",
    );
    if layer > 0 {
        let (share_sum, share_count, ruled_out) = ais_share.into_inner().unwrap();
        info!(
            layer,
            nodes_counted = share_count,
            avg_ais_percent = share_sum / share_count as f64,
            // Skipped: a bigram's bounds put every layout with these keys over the threshold
            nodes_ruled_out = ruled_out,
        );
    }
}

// cargo test --profile dev-opt --lib set_scorecast_base_scores
#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;
    use crate::{
        scorecast::scorecast::ScorecastEncodeable, settings::NUM_KEYS,
        solver::set_full_estimate2::tests::write_layer, util::ALPHABET_SET32,
    };

    const LETTERS: &str = "abcdefg";
    const LAYOUTS: [&[usize]; 4] = [&[4, 2], &[3, 3], &[3, 2], &[2, 2]];

    fn keep_min(scores: &mut HashMap<Set32, f32>, key: Set32, score: f32) {
        scores
            .entry(key)
            .and_modify(|existing| *existing = existing.min(score))
            .or_insert(score);
    }

    /// The bound (0 to 1) `bigram` gets when its node uses `combo_set`, or None for about a third of them, so
    /// partitions of the same letters get different AIS
    fn bound(bigram: Set32, combo_set: Set32) -> Option<f32> {
        let mix = bigram.0 ^ combo_set.0;
        (mix % 3 != 0).then(|| (mix % 5) as f32 / 4.0)
    }

    /// The layer's bigrams with `bound`, updated for layer 1 (the layer's 2-key nodes) if `updated`
    fn partial_ais(chunks: &LayerChunks, updated: bool) -> AISBigrams {
        let mut ais_bigrams = AISBigrams::new(NUM_KEYS, Set32::EMPTY);
        for &combo_set in chunks.metadata.iter().flat_map(|m| m.items.keys()) {
            for bigram in combo_set.subsets_of_size(2) {
                if let Some(score) = bound(bigram, combo_set) {
                    let remaining = ALPHABET_SET32.difference(combo_set);
                    ais_bigrams.insert_bigram_estimate(bigram, remaining, score);
                }
            }
        }
        if updated {
            ais_bigrams.mark_updated(1);
        }
        ais_bigrams
    }

    /// What `set_scorecast_base_scores` should record, from `bound` rather than `get_path_score`: the minimum
    /// score + AIS per letter set. A bigram with no bound adds 0, or rules its node out if `updated`: these nodes
    /// leave at least 21 letters for 8 keys. Also returns the minimum plain score per letter set and how many nodes
    /// were ruled out.
    fn expected_base_scores(
        chunks: &LayerChunks,
        updated: bool,
    ) -> (HashMap<Set32, f32>, HashMap<Set32, f32>, usize) {
        let (mut expected, mut min_scores, mut ruled_out) = (HashMap::new(), HashMap::new(), 0);
        for layout in 0..chunks.layouts.len() {
            let file = chunks.open(layout);
            for &combo_set in chunks.metadata[layout].items.keys() {
                for node in chunks.read(&file, layout, combo_set) {
                    keep_min(&mut min_scores, combo_set, node.score);
                    let bounds: Vec<Option<f32>> = node
                        .path
                        .keys
                        .iter()
                        .flat_map(|key| key.subsets_of_size(2))
                        .map(|bigram| bound(bigram, combo_set))
                        .collect();
                    if updated && bounds.contains(&None) {
                        ruled_out += 1;
                        continue;
                    }
                    let ais: f32 = bounds.into_iter().flatten().sum();
                    keep_min(&mut expected, combo_set, node.score + ais);
                }
            }
        }
        (expected, min_scores, ruled_out)
    }

    #[test]
    fn records_minimum_score_plus_ais_per_letter_set() {
        let dir = tempfile::tempdir().unwrap();
        let directory = dir.path().to_str().unwrap();
        write_layer(directory, LETTERS, &LAYOUTS);
        let layouts: Vec<Vec<usize>> = LAYOUTS.iter().map(|l| l.to_vec()).collect();
        let chunks = LayerChunks::load(directory, layouts.clone());

        // Never updated, so a bigram with no bound adds 0
        let ais_bigrams = partial_ais(&chunks, false);
        let scorecast = Scorecast::new(NUM_KEYS, Set32::EMPTY);
        set_scorecast_base_scores(1, &scorecast, &ais_bigrams, &layouts, directory);

        let (expected, min_scores, ruled_out) = expected_base_scores(&chunks, false);
        assert_eq!(ruled_out, 0);
        // The AIS has to change which partition is the minimum somewhere, or this only tests the scores
        assert!(expected
            .iter()
            .any(|(key_set, &score)| score != min_scores[key_set]));
        // Every combo set of 4 to 6 letters
        assert_eq!(expected.len(), 35 + 21 + 7);
        assert_eq!(
            ScorecastEncodeable::from_scorecast(&scorecast).current_pathkey_scores,
            expected
        );
    }

    #[test]
    fn ruled_out_nodes_are_not_recorded() {
        let dir = tempfile::tempdir().unwrap();
        let directory = dir.path().to_str().unwrap();
        write_layer(directory, LETTERS, &LAYOUTS);
        let layouts: Vec<Vec<usize>> = LAYOUTS.iter().map(|l| l.to_vec()).collect();
        let chunks = LayerChunks::load(directory, layouts.clone());

        let ais_bigrams = partial_ais(&chunks, true);
        let scorecast = Scorecast::new(NUM_KEYS, Set32::EMPTY);
        set_scorecast_base_scores(1, &scorecast, &ais_bigrams, &layouts, directory);

        let (expected, _, ruled_out) = expected_base_scores(&chunks, true);
        // Both have to happen, or this doesn't test skipping
        assert!(ruled_out > 0, "No node was ruled out");
        assert!(!expected.is_empty(), "Every node was ruled out");
        assert_eq!(
            ScorecastEncodeable::from_scorecast(&scorecast).current_pathkey_scores,
            expected
        );
    }
}
