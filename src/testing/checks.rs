use std::{
    collections::BTreeMap,
    fs::{self, File},
    path::{Path, PathBuf},
};

use bincode::config;
use gxhash::{HashMap, HashMapExt};
use itertools::Itertools;

use crate::{
    evaluation::evaluate::{config_to_10_arr_size, evaluate_arr},
    general::{freq_list::FreqList, partition_id::PartitionId, set32::Set32},
    globals::NUM_LETTERS,
    nodes::{node::get_node_path, node_metadata::NodeType, standard_node::StandardNode},
    solver::pending_marks::LayerChunks,
    util::{compare_letters, set32s_to_string},
};

/// Every node of one layer, by ID
pub type Layer = HashMap<PartitionId, StandardNode>;

/// Layouts written to `L{layer}`, from their directory names (`4_3_2`, or `root`)
pub fn layer_layouts(dir: &Path, layer: usize) -> Vec<Vec<usize>> {
    let standard = dir.join(format!("L{layer}/standard"));
    let Ok(entries) = fs::read_dir(&standard) else {
        return Vec::new();
    };
    let mut layouts: Vec<Vec<usize>> = entries
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.join("metadata.bin").exists())
        .map(|path| {
            let name = path.file_name().unwrap().to_str().unwrap().to_string();
            match name.as_str() {
                "root" => Vec::new(),
                _ => name.split('_').map(|len| len.parse().unwrap()).collect(),
            }
        })
        .collect();
    layouts.sort();
    layouts
}

pub fn read_layer(dir: &Path, layer: usize) -> Layer {
    let layouts = layer_layouts(dir, layer);
    let mut nodes = Layer::new();
    if layouts.is_empty() {
        return nodes;
    }
    let directory = dir.to_str().unwrap();
    let chunks = LayerChunks::load(directory, layouts);
    for (i, layout) in chunks.layouts.iter().enumerate() {
        // Read-only, since this may be test data
        let file = File::open(get_node_path(directory, layout, NodeType::Standard))
            .expect("Failed to open node file");
        for &combo_set in chunks.metadata[i].items.keys() {
            for node in chunks.read(&file, i, combo_set) {
                let keys = set32s_to_string(&node.path.keys);
                assert!(
                    nodes.insert(node.path.value, node).is_none(),
                    "{keys} is in L{layer} twice"
                );
            }
        }
    }
    nodes
}

/// `L0` (the root) to `L{last_layer}`, indexed by layer
pub fn read_layers(dir: &Path, last_layer: usize) -> Vec<Layer> {
    (0..=last_layer)
        .map(|layer| read_layer(dir, layer))
        .collect()
}

/// Node count of each layout in `layer`
pub fn count_by_layout(layer: &Layer) -> BTreeMap<Vec<usize>, usize> {
    let mut counts = BTreeMap::new();
    for node in layer.values() {
        let layout: Vec<usize> = node
            .path
            .keys
            .iter()
            .map(|key| key.count_ones() as usize)
            .collect();
        *counts.entry(layout).or_insert(0) += 1;
    }
    counts
}

/// The nodes of `layer` sorted by ID, so a sample of them is the same on every run
pub fn sorted_nodes(layer: &Layer) -> Vec<&StandardNode> {
    let mut nodes: Vec<&StandardNode> = layer.values().collect();
    nodes.sort_by_key(|node| node.path.value);
    nodes
}

/// The reference scorer: letters on no key are singletons
pub fn brute_force_score(freq_list: &FreqList, keys: &[Set32]) -> f32 {
    evaluate_arr(freq_list, &keys.to_vec(), &mut HashMap::new(), f32::INFINITY)
}

/// Panics unless every node's score is within `rel_tol` of the brute-force score. Returns how many were checked.
pub fn assert_scores_match<'a>(
    nodes: impl IntoIterator<Item = &'a StandardNode>,
    freq_list: &FreqList,
    rel_tol: f32,
    context: &str,
) -> usize {
    let mut checked = 0;
    let mut wrong = Vec::new();
    for node in nodes {
        checked += 1;
        let expected = brute_force_score(freq_list, &node.path.keys);
        if (node.score - expected).abs() > rel_tol * expected.abs() {
            wrong.push(format!(
                "{}: {} (brute force {expected})",
                set32s_to_string(&node.path.keys),
                node.score
            ));
        }
    }
    assert!(
        wrong.is_empty(),
        "{context}: {} of {checked} scores differ from brute force, e.g. {:?}",
        wrong.len(),
        &wrong[..wrong.len().min(10)]
    );
    checked
}

/// The reference for `PathScores::bigram_totals`, from the dictionary alone: each 2-letter key of `keys`, in path
/// order, with the interactions `final_evaluate_bigrams` assigns to it. Each pair of words that collides under `keys`
/// is a conditional on the letters where they differ, S, costing the less frequent word's frequency. If `keys`
/// restricted to S has 2 or more keys, the cost is split equally among the restricted keys with exactly 2 letters,
/// counting pairs inside bigger keys of `keys`. Each of those that is a 2-letter key of `keys` gets its share.
pub fn brute_force_bigram_scores(freq_list: &FreqList, keys: &[Set32]) -> Vec<(Set32, f64)> {
    let mut path = keys.to_vec();
    path.sort_by(|a, b| compare_letters(*b, *a));
    let mut totals: Vec<(Set32, f64)> = path
        .iter()
        .filter(|key| key.count_ones() == 2)
        .map(|&key| (key, 0.0))
        .collect();
    let (digits, _) = config_to_10_arr_size(&path);
    // Words that type the same digits, most frequent first like freq_list
    let mut collisions: HashMap<Vec<u8>, Vec<&(Vec<u8>, f32)>> = HashMap::new();
    for entry in freq_list {
        let typed = entry.0.iter().map(|&letter| digits[letter as usize]).collect();
        collisions.entry(typed).or_default().push(entry);
    }
    for words in collisions.values() {
        for (i, (word, _)) in words.iter().copied().enumerate() {
            for (other, freq) in words[i + 1..].iter().copied() {
                let differ = word
                    .iter()
                    .zip(other)
                    .filter(|(a, b)| a != b)
                    .fold(Set32::EMPTY, |set, (&a, &b)| set.add(a as u32).add(b as u32));
                let restricted: Vec<Set32> = path
                    .iter()
                    .map(|key| key.intersect(differ))
                    .filter(|key| key.count_ones() >= 2)
                    .collect();
                let used_bigrams: Vec<Set32> =
                    restricted.iter().copied().filter(|key| key.count_ones() == 2).collect();
                if restricted.len() < 2 || used_bigrams.is_empty() {
                    continue;
                }
                let share = *freq as f64 / used_bigrams.len() as f64;
                for bigram in used_bigrams {
                    if let Some((_, total)) = totals.iter_mut().find(|(key, _)| *key == bigram) {
                        *total += share;
                    }
                }
            }
        }
    }
    totals
}

/// Panics unless every node's bigram totals match `brute_force_bigram_scores`, within `rel_tol` of the node's score.
/// Returns how many were checked.
pub fn assert_bigram_scores_match<'a>(
    nodes: impl IntoIterator<Item = &'a StandardNode>,
    freq_list: &FreqList,
    rel_tol: f32,
    context: &str,
) -> usize {
    let describe = |totals: &[(Set32, f64)]| {
        totals
            .iter()
            .map(|(bigram, total)| format!("{} {total}", set32s_to_string(&[*bigram])))
            .join(", ")
    };
    let mut checked = 0;
    let mut wrong = Vec::new();
    for node in nodes {
        checked += 1;
        let expected = brute_force_bigram_scores(freq_list, &node.path.keys);
        let actual: Vec<(Set32, f64)> = node
            .path_scores
            .bigram_totals()
            .map(|(bigram, total)| (bigram, total as f64))
            .collect();
        let tol = (rel_tol * node.score.abs()) as f64;
        let same = expected.len() == actual.len()
            && expected.iter().all(|(bigram, e)| {
                actual
                    .iter()
                    .any(|(other, a)| other == bigram && (a - e).abs() <= tol)
            });
        if !same {
            wrong.push(format!(
                "{}: [{}] (brute force [{}])",
                set32s_to_string(&node.path.keys),
                describe(&actual),
                describe(&expected)
            ));
        }
    }
    assert!(
        wrong.is_empty(),
        "{context}: {} of {checked} bigram scores differ from brute force, e.g. {:?}",
        wrong.len(),
        &wrong[..wrong.len().min(10)]
    );
    checked
}

/// Every way to split `letters` into exactly `num_blocks` keys, singletons included
pub fn set_partitions(letters: Set32, num_blocks: usize) -> Vec<Vec<Set32>> {
    fn place(letters: &[u32], blocks: &mut Vec<Set32>, num_blocks: usize, out: &mut Vec<Vec<Set32>>) {
        let Some((&letter, rest)) = letters.split_first() else {
            if blocks.len() == num_blocks {
                out.push(blocks.clone());
            }
            return;
        };
        if blocks.len() + letters.len() < num_blocks {
            return;
        }
        for i in 0..blocks.len() {
            blocks[i] = blocks[i].add(letter);
            place(rest, blocks, num_blocks, out);
            blocks[i] = blocks[i].remove(letter);
        }
        if blocks.len() < num_blocks {
            blocks.push(Set32::singleton(letter));
            place(rest, blocks, num_blocks, out);
            blocks.pop();
        }
    }
    let mut out = Vec::new();
    place(&letters.ones_indices(), &mut Vec::new(), num_blocks, &mut out);
    out
}

/// The keys with 2 or more letters, which are all a path stores
pub fn multi_letter_keys(blocks: &[Set32]) -> Vec<Set32> {
    blocks
        .iter()
        .copied()
        .filter(|key| key.count_ones() >= 2)
        .collect()
}

/// Number of keys the node's layout has once its unused letters are singleton keys
pub fn total_keys(node: &StandardNode) -> usize {
    node.path.keys.len() + NUM_LETTERS - node.path.key_set.count_ones() as usize
}

/// The lowest-scoring node of any layer that has exactly `target_num_keys` keys, singletons included
pub fn best_solution(layers: &[Layer], target_num_keys: usize) -> Option<&StandardNode> {
    layers
        .iter()
        .flat_map(|layer| layer.values())
        .filter(|node| total_keys(node) == target_num_keys)
        .min_by(|a, b| a.score.total_cmp(&b.score))
}

/// Every sub-layout of `keys` made of n of its multi-letter keys, for n up to the last layer in `layers`, must be in
/// `L{n}`. It must also be valid when it has children to make (n < `target_num_keys`). With admissible bounds this
/// holds for any layout scoring under the threshold.
pub fn assert_layout_survives(
    layers: &[Layer],
    keys: &[Set32],
    target_num_keys: usize,
    context: &str,
) {
    let keys = multi_letter_keys(keys);
    let mut missing = Vec::new();
    for n in 1..=keys.len().min(layers.len() - 1) {
        for sub_layout in keys.iter().copied().combinations(n) {
            let id = PartitionId::from_keys(&sub_layout);
            match layers[n].get(&id) {
                None => missing.push(format!("{} not in L{n}", set32s_to_string(&sub_layout))),
                Some(node) if n < target_num_keys && !node.is_valid => missing.push(format!(
                    "{} in L{n} is not valid (score {})",
                    set32s_to_string(&sub_layout),
                    node.score
                )),
                Some(_) => {}
            }
        }
    }
    assert!(
        missing.is_empty(),
        "{context}: sub-layouts of {} were pruned: {:?}",
        set32s_to_string(&keys),
        &missing[..missing.len().min(10)]
    );
}

/// Panics unless both layers hold the same nodes with the same score bits and flags. Compared by node rather than
/// by file, since the writer appends chunks in whatever order the workers finish.
pub fn assert_same_nodes(expected: &Layer, actual: &Layer, context: &str) {
    let describe = |node: &StandardNode| {
        format!(
            "{} (score {}, is_valid_set {}, is_valid {})",
            set32s_to_string(&node.path.keys),
            node.score,
            node.is_valid_set,
            node.is_valid
        )
    };
    let mut diffs = Vec::new();
    for (id, node) in expected {
        match actual.get(id) {
            None => diffs.push(format!("missing {}", describe(node))),
            Some(other)
                if other.score.to_bits() != node.score.to_bits()
                    || other.is_valid_set != node.is_valid_set
                    || other.is_valid != node.is_valid =>
            {
                diffs.push(format!("{} became {}", describe(node), describe(other)))
            }
            Some(_) => {}
        }
    }
    for (id, node) in actual {
        if !expected.contains_key(id) {
            diffs.push(format!("extra {}", describe(node)));
        }
    }
    assert!(
        diffs.is_empty(),
        "{context}: {} nodes differ ({} expected, {} actual), e.g. {:?}",
        diffs.len(),
        expected.len(),
        actual.len(),
        &diffs[..diffs.len().min(10)]
    );
}

/// Clears `is_valid_set` and `is_valid` on every node of `layouts`, in place, so a full estimate starts over
pub fn reset_flags(dir: &Path, layouts: Vec<Vec<usize>>) {
    let chunks = LayerChunks::load(dir.to_str().unwrap(), layouts);
    for i in 0..chunks.layouts.len() {
        let file = chunks.open(i);
        for &combo_set in chunks.metadata[i].items.keys() {
            let mut nodes = chunks.read(&file, i, combo_set);
            for node in &mut nodes {
                node.is_valid_set = false;
                node.is_valid = false;
            }
            let bytes = bincode::encode_to_vec(&nodes, config::standard()).unwrap();
            chunks.write(&file, i, combo_set, &bytes);
        }
    }
}

/// Copies a directory tree. Symlinks are followed, so the copy is independent of what they point into.
pub fn copy_dir(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap() {
        let path = entry.unwrap().path();
        let target = to.join(path.file_name().unwrap());
        if path.is_dir() {
            copy_dir(&path, &target);
        } else {
            fs::copy(&path, &target).unwrap();
        }
    }
}

/// Every file under `dir`, by path relative to it
pub fn read_tree(dir: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut files = BTreeMap::new();
    let mut dirs = vec![dir.to_path_buf()];
    while let Some(current) = dirs.pop() {
        for entry in fs::read_dir(current).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                dirs.push(path);
            } else {
                let bytes = fs::read(&path).unwrap();
                files.insert(path.strip_prefix(dir).unwrap().to_path_buf(), bytes);
            }
        }
    }
    files
}

/// Panics unless the two trees hold the same files, byte for byte
pub fn assert_same_files(expected: &Path, actual: &Path, context: &str) {
    let expected = read_tree(expected);
    let actual = read_tree(actual);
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
