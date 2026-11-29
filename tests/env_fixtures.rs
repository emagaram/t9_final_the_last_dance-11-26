//! Solver runs on the 20k dictionary, replayed from the test data in `test_envs/{l1_20k,l2_20k}/data/`. Both are
//! generated on EC2, so their tests are ignored by default. On EC2:
//! cargo run --release --bin gen_test_data -- l1_20k
//! cargo test --release --test env_fixtures -- --ignored
#![cfg(not(feature = "tiny"))]

use t9_project::{
    create_set32s_vec,
    general::freq_list::create_freq_list,
    scorecast::scorecast::Scorecast,
    settings::FULL_ESTIMATE_CACHE_BYTES,
    solver::{set_full_estimate::set_full_estimate, set_full_estimate2::set_full_estimate2},
    testing::{
        checks::{
            assert_bigram_scores_match, assert_layout_survives, assert_same_files,
            assert_same_nodes, assert_scores_match, brute_force_score, copy_dir, layer_layouts,
            read_layer, read_layers, reset_flags, sorted_nodes,
        },
        envs::TestEnv,
        fixture::{load, solver_lock},
    },
};

/// Brute force reads the whole dictionary per node, so it checks about this many nodes of the layer
const SAMPLE: usize = 2000;
/// The solver adds up f32 sub-path scores, the brute force adds f64 word frequencies
const REL_TOL: f32 = 1e-5;

/// Reruns the env's last layer with the current code, and checks it against the test data, brute force (scores and
/// bigram scores) and the known layout
fn check_replay(name: &str) {
    let env = &TestEnv::load(name);
    let fixture = load(env);
    let layer = env.num_layers;
    let replay = fixture.replay(layer);
    // Earlier layers are the test data's, through symlinks
    let layers = read_layers(replay.path(), layer);
    assert_same_nodes(
        &read_layer(&fixture.dir, layer),
        &layers[layer],
        &format!("{} L{layer} replay vs test data", env.name),
    );

    let freq_list = create_freq_list(env.dict_path().to_str().unwrap());
    let nodes = sorted_nodes(&layers[layer]);
    let stride = (nodes.len() / SAMPLE).max(1);
    let sample: Vec<_> = nodes.into_iter().step_by(stride).collect();
    let context = format!("{} L{layer}", env.name);
    assert_scores_match(sample.iter().copied(), &freq_list, REL_TOL, &context);
    assert_bigram_scores_match(sample.iter().copied(), &freq_list, REL_TOL, &context);

    if let Some(known) = &env.known_layout {
        let keys = create_set32s_vec!(known);
        let score = brute_force_score(&freq_list, &keys);
        assert!(
            score <= env.threshold,
            "{known} scores {score}, over the {} threshold {}",
            env.name,
            env.threshold
        );
        assert_layout_survives(&layers, &keys, env.target_num_keys, &env.name);
    }
}

#[test]
#[ignore = "ec2 test data"]
fn l1_20k_replay() {
    check_replay("l1_20k");
}

#[test]
#[ignore = "ec2 test data"]
fn l2_20k_replay() {
    check_replay("l2_20k");
}

/// Recomputes the last layer's flags from scratch, on copies of the test data, with set_full_estimate and with
/// set_full_estimate2 (with and without flushing). The copies must match byte for byte, and the test data's flags.
fn check_full_estimates(name: &str) {
    let env = &TestEnv::load(name);
    let fixture = load(env);
    let layer = env.num_layers;
    let layer_dir = format!("L{layer}");
    let layouts = layer_layouts(&fixture.dir, layer);
    let scorecast = Scorecast::read(fixture.scorecast_path(layer).to_str().unwrap())
        .expect("Failed to read scorecast");
    let ais_bigrams = fixture.ais_bigrams(layer);
    let copy = || {
        let dir = tempfile::tempdir().unwrap();
        copy_dir(&fixture.dir.join(&layer_dir), &dir.path().join(&layer_dir));
        reset_flags(dir.path(), layouts.clone());
        dir
    };
    let _lock = solver_lock();

    let original = copy();
    set_full_estimate(
        &scorecast,
        &ais_bigrams,
        &layouts,
        original.path().to_str().unwrap(),
        env.threshold,
    );
    assert_same_nodes(
        &read_layer(&fixture.dir, layer),
        &read_layer(original.path(), layer),
        &format!("{} L{layer} set_full_estimate vs test data", env.name),
    );
    // The cap never flushes, then flushes now and then
    for cap in [FULL_ESTIMATE_CACHE_BYTES, 1 << 20] {
        let context = format!("{} L{layer} set_full_estimate2 with cap {cap}", env.name);
        let dir = copy();
        let stats = set_full_estimate2(
            &scorecast,
            &ais_bigrams,
            &layouts,
            dir.path().to_str().unwrap(),
            env.threshold,
            cap,
        );
        assert_eq!(stats.pending_bytes, 0, "{context}");
        assert_same_files(
            &original.path().join(&layer_dir),
            &dir.path().join(&layer_dir),
            &context,
        );
    }
}

#[test]
#[ignore = "ec2 test data"]
fn l1_20k_full_estimates_match() {
    check_full_estimates("l1_20k");
}

#[test]
#[ignore = "ec2 test data"]
fn l2_20k_full_estimates_match() {
    check_full_estimates("l2_20k");
}
