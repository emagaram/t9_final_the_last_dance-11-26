use std::{
    fs::File,
    sync::atomic::{AtomicUsize, Ordering},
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
/// keys still to be placed.
pub fn set_scorecast_base_scores(
    scorecast: &Scorecast,
    ais_bigrams: &AISBigrams,
    layouts: &[Vec<usize>],
    directory: &str,
) {
    let span_base_scores = span!(
        Level::INFO,
        "set_scorecast_base_scores",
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

    let stats = run_read_calc(
        tasks,
        |(layout, batch)| {
            batch
                .iter()
                .map(|&combo_set| chunks.read(&files[layout], layout, combo_set))
                .collect::<Vec<_>>()
        },
        |batch| {
            for nodes in batch {
                for node in &nodes {
                    let ais = ais_bigrams.get_path_score(&node.path);
                    scorecast.update_current_base_scores(node.path.key_set, node.score + ais);
                }
                nodes_seen.fetch_add(nodes.len(), Ordering::Relaxed);
            }
        },
    );

    info!(
        nodes_seen = nodes_seen.load(Ordering::Relaxed),
        elapsed = ?start.elapsed(),
        average_reader_channel_fullness = stats.avg_fullness(),
        "Finished set_scorecast_base_scores",
    );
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

    #[test]
    fn records_minimum_score_plus_ais_per_letter_set() {
        let dir = tempfile::tempdir().unwrap();
        let directory = dir.path().to_str().unwrap();
        write_layer(directory, LETTERS, &LAYOUTS);
        let layouts: Vec<Vec<usize>> = LAYOUTS.iter().map(|l| l.to_vec()).collect();
        let chunks = LayerChunks::load(directory, layouts.clone());

        // Bounds (0 to 1) for most of the layer's bigrams, so partitions of the same letters get different AIS
        let mut ais_bigrams = AISBigrams::new(NUM_KEYS, Set32::EMPTY);
        for &combo_set in chunks.metadata.iter().flat_map(|m| m.items.keys()) {
            for bigram in combo_set.subsets_of_size(2) {
                if (bigram.0 ^ combo_set.0) % 3 != 0 {
                    let score = ((bigram.0 ^ combo_set.0) % 5) as f32 / 4.0;
                    ais_bigrams.insert_bigram_estimate(
                        bigram,
                        ALPHABET_SET32.difference(combo_set),
                        score,
                    );
                }
            }
        }

        let scorecast = Scorecast::new(NUM_KEYS, Set32::EMPTY);
        set_scorecast_base_scores(&scorecast, &ais_bigrams, &layouts, directory);

        let mut expected = HashMap::new();
        let mut min_scores = HashMap::new();
        for layout in 0..chunks.layouts.len() {
            let file = chunks.open(layout);
            for &combo_set in chunks.metadata[layout].items.keys() {
                for node in chunks.read(&file, layout, combo_set) {
                    let ais = ais_bigrams.get_path_score(&node.path);
                    keep_min(&mut expected, node.path.key_set, node.score + ais);
                    keep_min(&mut min_scores, node.path.key_set, node.score);
                }
            }
        }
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
}
