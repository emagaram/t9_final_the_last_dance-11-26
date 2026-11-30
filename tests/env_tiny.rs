//! Solves on the 6-letter alphabet (test_envs/tiny_*), checked by hand and against brute force. They are solved
//! fresh on every run, so they need no generated test data.
//! cargo test --profile dev-opt --features tiny --test env_tiny
#![cfg(feature = "tiny")]

use gxhash::HashSet;
use t9_project::{
    create_set32_str,
    general::{freq_list::create_freq_list, partition_id::PartitionId, set32::Set32},
    solver::best_solution::BestSolution,
    testing::{
        checks::{
            assert_bigram_scores_match, assert_layout_survives, assert_scores_match,
            best_solution, brute_force_score, count_by_layout, multi_letter_keys, read_layers,
            set_partitions, total_keys, Layer,
        },
        envs::TestEnv,
        fixture::run_fresh,
    },
    util::{set32s_to_string, ALPHABET_SET32},
};

/// Whether some key holds all of `letters`
fn together(keys: &[Set32], letters: &str) -> bool {
    let letters = create_set32_str!(letters);
    keys.iter().any(|key| letters.difference(*key).is_empty())
}

/// tiny_l1's and tiny_l2's dict.json scored by hand. Two words collide when they have the same length and their
/// letters at each position share a key, and the collision costs the less frequent word's frequency:
/// - "a" 16, "b" 8 and "c" 4: ab costs 8, ac 4 and bc 4
/// - "ad" 2 and "ce" 1: a must share a key with c, and d with e. Costs 1.
fn hand_score(keys: &[Set32]) -> f32 {
    let cost = |letters: &str, cost: f32| if together(keys, letters) { cost } else { 0.0 };
    cost("ab", 8.0) + cost("ac", 4.0) + cost("bc", 4.0) + ad_ce(keys)
}

/// The only conditional on letters from two keys: "ad" and "ce" with ac on one key and de on another
fn ad_ce(keys: &[Set32]) -> f32 {
    if together(keys, "ac") && together(keys, "de") {
        1.0
    } else {
        0.0
    }
}

/// tiny_l1's and tiny_l2's bigram scores by hand. "ad"/"ce" is the only interaction between keys. Restricted to its
/// letters the path is [ac, de], so ac and de get half each. A half counts only for a key by itself: in [acf, de]
/// de gets half and no key gets the other.
fn hand_bigram_score(keys: &[Set32], bigram: Set32) -> f32 {
    if bigram == create_set32_str!("ac") || bigram == create_set32_str!("de") {
        ad_ce(keys) / 2.0
    } else {
        0.0
    }
}

fn score_of(layer: &Layer, keys: &str) -> Option<f32> {
    let keys: Vec<Set32> = keys.split(',').map(|key| create_set32_str!(key)).collect();
    layer.get(&PartitionId::from_keys(&keys)).map(|node| node.score)
}

/// Checks every node's score and bigram scores against `hand_score` and `hand_bigram_score`
fn assert_hand_scores(layers: &[Layer]) {
    for (n, layer) in layers.iter().enumerate().skip(1) {
        for node in layer.values() {
            let keys = &node.path.keys;
            assert_eq!(node.score, hand_score(keys), "L{n} {}", set32s_to_string(keys));
            let two_letter_keys: Vec<Set32> =
                keys.iter().copied().filter(|key| key.count_ones() == 2).collect();
            let bigrams: Vec<(Set32, f32)> = node.path_scores.bigram_totals().collect();
            assert_eq!(
                bigrams.iter().map(|&(bigram, _)| bigram).collect::<Vec<_>>(),
                two_letter_keys,
                "L{n} {}: one bigram score per 2-letter key, in path order",
                set32s_to_string(keys)
            );
            for (bigram, total) in bigrams {
                assert_eq!(
                    total,
                    hand_bigram_score(keys, bigram),
                    "L{n} {} bigram {}",
                    set32s_to_string(keys),
                    set32s_to_string(&[bigram])
                );
            }
        }
    }
}

#[test]
fn tiny_l1_matches_hand_calculation() {
    let env = TestEnv::load("tiny_l1");
    let run = run_fresh(&env, env.threshold);
    let layers = read_layers(run.path(), 1);
    // A lone key has nothing to interact with, so every bigram score is 0
    assert_hand_scores(&layers);

    // With 2 keys the first holds 2 to 5 letters. Every key under the 8.5 threshold is kept, so only the keys with
    // a, b and c (16, or 17 with d and e) are missing: 1 of the 20 3-letter keys, abcd, abce and abcf of the 15
    // 4-letter keys, and abcde, abcdf and abcef of the 6 5-letter keys.
    let counts: Vec<(Vec<usize>, usize)> = count_by_layout(&layers[1]).into_iter().collect();
    assert_eq!(
        counts,
        [
            (vec![2], 15),
            (vec![3], 19),
            (vec![4], 12),
            (vec![5], 3)
        ]
    );
    let l1 = &layers[1];
    assert_eq!(score_of(l1, "ab"), Some(8.0));
    assert_eq!(score_of(l1, "ac"), Some(4.0));
    assert_eq!(score_of(l1, "de"), Some(0.0));
    assert_eq!(score_of(l1, "acd"), Some(4.0));
    // ac, and ad collides with ce
    assert_eq!(score_of(l1, "acde"), Some(5.0));
    assert_eq!(score_of(l1, "abdef"), Some(8.0));
    assert_eq!(score_of(l1, "abc"), None);
    assert_eq!(score_of(l1, "abcde"), None);

    // Only L1 has run, but a 5-letter key and a single letter make 2 keys. Of the 3, bcdef costs 4 (bc), acdef 5
    // (ac, and ad collides with ce) and abdef 8 (ab).
    let best = BestSolution::read(run.path().to_str().unwrap()).expect("No best.json");
    assert_eq!(best.keys, ["bcdef", "a"]);
    assert_eq!(best.score, 4.0);
    assert_eq!(best.layer, 1);
    assert_eq!(best.num_complete_nodes, 3);
    assert!(!best.all_layers_done);
}

#[test]
fn tiny_l2_matches_hand_calculation() {
    let env = TestEnv::load("tiny_l2");
    let run = run_fresh(&env, env.threshold);
    let layers = read_layers(run.path(), 2);
    assert_hand_scores(&layers);

    // The interaction is scored in the 5 layouts with ac and de on different keys, one of them a key by itself:
    // [ac, de], [bde, ac], [def, ac], [bdef, ac] and [acf, de] (5 each, under the threshold). [abc, de] and
    // [abcf, de] cost 17.
    let with_interaction: HashSet<PartitionId> = layers[2]
        .values()
        .filter(|node| {
            node.path_scores
                .bigram_totals()
                .any(|(_, total)| total > 0.0)
        })
        .map(|node| node.path.value)
        .collect();
    let expected: HashSet<PartitionId> = ["ac,de", "bde,ac", "def,ac", "bdef,ac", "acf,de"]
        .iter()
        .map(|keys| PartitionId::from_keys(&keys.split(',').map(|k| create_set32_str!(k)).collect::<Vec<_>>()))
        .collect();
    assert_eq!(with_interaction, expected);

    // a, b and c collide in pairs, so with 2 keys two of them share one. ab costs 8, ac and bc 4 each, and ac costs 1
    // more when d and e share a key too. So the best score is 4, with b and c together and a apart (d, e and f
    // anywhere: 8 layouts), or a and c together, b apart and d apart from e (f anywhere: 4 layouts).
    let optimal: HashSet<PartitionId> = set_partitions(ALPHABET_SET32, 2)
        .into_iter()
        .filter(|blocks| {
            let t = |letters| together(blocks, letters);
            (t("bc") && !t("ab")) || (t("ac") && !t("ab") && !t("de"))
        })
        .map(|blocks| PartitionId::from_keys(&multi_letter_keys(&blocks)))
        .collect();
    assert_eq!(optimal.len(), 12);
    assert_eq!(best_solution(&layers, 2).map(|node| node.score), Some(4.0));
    let found: HashSet<PartitionId> = layers
        .iter()
        .flat_map(|layer| layer.values())
        .filter(|node| total_keys(node) == 2 && node.score == 4.0)
        .map(|node| node.path.value)
        .collect();
    assert_eq!(found, optimal);
}

/// The lowest threshold `score` is under
fn just_above(score: f32) -> f32 {
    score + score.abs().max(1.0) * 1e-4
}

/// Runs `env` unpruned, pruned to the better half of the complete layouts and at the tightest threshold the optimum
/// survives, and checks every node against brute force
fn assert_matches_brute_force(env: &TestEnv) {
    assert_eq!(env.num_layers, env.target_num_keys, "Only complete solves have an optimum");
    let freq_list = create_freq_list(env.dict_path().to_str().unwrap());
    let mut complete: Vec<(Vec<Set32>, f32)> = set_partitions(ALPHABET_SET32, env.target_num_keys)
        .into_iter()
        .map(|blocks| {
            let keys = multi_letter_keys(&blocks);
            let score = brute_force_score(&freq_list, &keys);
            (keys, score)
        })
        .collect();
    complete.sort_by(|a, b| a.1.total_cmp(&b.1));
    let optimum = complete[0].1;

    for threshold in [
        f32::INFINITY,
        just_above(complete[complete.len() / 2].1),
        just_above(optimum),
    ] {
        let context = format!("{} at threshold {threshold}", env.name);
        let run = run_fresh(env, threshold);
        let layers = read_layers(run.path(), env.num_layers);
        for (n, layer) in layers.iter().enumerate().skip(1) {
            let context = format!("{context}, L{n}");
            assert_scores_match(layer.values(), &freq_list, 1e-6, &context);
            assert_bigram_scores_match(layer.values(), &freq_list, 1e-6, &context);
            assert!(
                layer.values().all(|node| node.score <= threshold),
                "{context}: a node is over the threshold"
            );
        }
        for (keys, _) in complete.iter().filter(|(_, score)| *score < threshold) {
            assert_layout_survives(&layers, keys, env.target_num_keys, &context);
        }
        assert_eq!(
            best_solution(&layers, env.target_num_keys).map(|node| node.score),
            Some(optimum),
            "{context}"
        );

        let best = BestSolution::read(run.path().to_str().unwrap()).expect("No best.json");
        let keys = best.key_sets();
        assert_eq!(keys.len(), env.target_num_keys, "{context}");
        assert_eq!(
            keys.iter().fold(Set32::EMPTY, |acc, key| acc.union(*key)),
            ALPHABET_SET32,
            "{context}: best.json's keys miss a letter"
        );
        assert_eq!(
            keys.iter().map(|key| key.count_ones()).sum::<u32>(),
            ALPHABET_SET32.count_ones(),
            "{context}: best.json's keys overlap"
        );
        assert_eq!(best.score, optimum, "{context}");
        // Ties go to the lowest ID in any layer, so the pick doesn't depend on the order chunks are read in.
        // tiny_l1_matches_hand_calculation covers a best layout outside the last layer.
        let lowest_optimal = complete
            .iter()
            .filter(|(_, score)| *score == optimum)
            .map(|(keys, _)| PartitionId::from_keys(keys))
            .min();
        assert_eq!(
            Some(PartitionId::from_keys(&multi_letter_keys(&keys))),
            lowest_optimal,
            "{context}: best.json has {}",
            best.keys.join(" ")
        );
        assert!(best.all_layers_done, "{context}");
    }
}

#[test]
fn tiny_l2_matches_brute_force() {
    assert_matches_brute_force(&TestEnv::load("tiny_l2"));
}

#[test]
fn tiny_random_matches_brute_force() {
    assert_matches_brute_force(&TestEnv::load("tiny_random"));
}

#[test]
fn tiny_excluded_matches_brute_force() {
    assert_matches_brute_force(&TestEnv::load("tiny_excluded"));
}
