use std::{cmp::Ordering, fs, fs::File};

use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use tracing::{info, warn};

use crate::{
    create_set32_str,
    general::set32::Set32,
    globals::NUM_LETTERS,
    nodes::{node::get_node_path, node_metadata::NodeType, standard_node::StandardNode},
    solver::{pending_marks::LayerChunks, util::is_complete_layout},
    util::{compare_letters, set32_to_string, ALPHABET_SET32},
};

/// The lowest-scoring complete layout on disk, saved as `{directory}/best.json` at the end of every solver run
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BestSolution {
    pub score: f32,
    /// All `target_num_keys` keys in canonical order, so single letters come last
    pub keys: Vec<String>,
    /// The layer it is in, which is its number of keys with 2 or more letters
    pub layer: usize,
    /// Nodes of complete layouts on disk, all of which scored under the threshold
    pub num_complete_nodes: usize,
    /// Until every layer has run, a later one may hold a better layout
    pub all_layers_done: bool,
}

impl BestSolution {
    pub fn get_path(directory: &str) -> String {
        format!("{}/best.json", directory)
    }

    pub fn read(directory: &str) -> Option<Self> {
        let text = fs::read_to_string(Self::get_path(directory)).ok()?;
        Some(serde_json::from_str(&text).expect("Invalid best solution file"))
    }

    pub fn key_sets(&self) -> Vec<Set32> {
        self.keys.iter().map(|key| create_set32_str!(key)).collect()
    }
}

/// Finds the lowest-scoring node of the complete layouts among `layouts` and saves it to `{directory}/best.json`.
/// Unused letters are single-letter keys, so a layout with fewer than `target_num_keys` keys is complete when it
/// leaves exactly enough letters over. Those are in earlier layers, so this searches every layer, not just the last.
pub fn save_best_solution<'a>(
    directory: &str,
    layouts: impl IntoIterator<Item = &'a Vec<usize>>,
    target_num_keys: usize,
    all_layers_done: bool,
) -> Option<BestSolution> {
    let complete: Vec<Vec<usize>> = layouts
        .into_iter()
        .filter(|layout| is_complete_layout(layout, target_num_keys, NUM_LETTERS))
        .cloned()
        .collect();
    let (best, num_complete_nodes) = lowest_node(directory, complete);
    let Some(best) = best else {
        if all_layers_done {
            warn!("No complete layout scored under the threshold, so the threshold is below the optimum");
        } else {
            info!("No complete layout yet");
        }
        return None;
    };
    let keys = all_keys(&best);
    assert_eq!(keys.len(), target_num_keys, "Best layout has the wrong number of keys");
    let solution = BestSolution {
        score: best.score,
        keys: keys.into_iter().map(set32_to_string).collect(),
        layer: best.path.keys.len(),
        num_complete_nodes,
        all_layers_done,
    };
    fs::write(
        BestSolution::get_path(directory),
        serde_json::to_string_pretty(&solution).unwrap(),
    )
    .expect("Failed to write best solution");
    info!(
        score = solution.score,
        keys = %solution.keys.join(" "),
        layer = solution.layer,
        num_complete_nodes,
        all_layers_done,
        "Best layout"
    );
    Some(solution)
}

/// The lowest-scoring node in the files of `layouts` and how many nodes they hold, reading a chunk at a time
fn lowest_node(directory: &str, layouts: Vec<Vec<usize>>) -> (Option<StandardNode>, usize) {
    let chunks = LayerChunks::load(directory, layouts);
    let mut best = None;
    let mut count = 0;
    for (i, layout) in chunks.layouts.iter().enumerate() {
        // Read-only, since earlier layers may be symlinks into test data
        let file = File::open(get_node_path(directory, layout, NodeType::Standard))
            .expect("Failed to open node file");
        let combo_sets: Vec<Set32> = chunks.metadata[i].items.keys().copied().collect();
        let (layout_best, layout_count) = combo_sets
            .par_iter()
            .map(|&combo_set| {
                let nodes = chunks.read(&file, i, combo_set);
                let count = nodes.len();
                (nodes.into_iter().min_by(by_score), count)
            })
            .reduce(|| (None, 0), |(a, m), (b, n)| (lower(a, b), m + n));
        best = lower(best, layout_best);
        count += layout_count;
    }
    (best, count)
}

/// Lowest score first, then lowest ID, so ties don't depend on the order chunks are read in
fn by_score(a: &StandardNode, b: &StandardNode) -> Ordering {
    a.score
        .total_cmp(&b.score)
        .then(a.path.value.cmp(&b.path.value))
}

fn lower(a: Option<StandardNode>, b: Option<StandardNode>) -> Option<StandardNode> {
    a.into_iter().chain(b).min_by(by_score)
}

/// The node's keys and its unused letters as single-letter keys, in canonical order
fn all_keys(node: &StandardNode) -> Vec<Set32> {
    let unused = ALPHABET_SET32.difference(node.path.key_set);
    let mut keys = node.path.keys.clone();
    keys.extend(unused.ones_indices().into_iter().map(Set32::singleton));
    keys.sort_by(|a, b| compare_letters(*b, *a));
    keys
}
