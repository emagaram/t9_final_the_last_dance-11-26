use std::{
    sync::atomic::{fence, AtomicUsize},
    time::{Duration, Instant},
};

use crate::{
    evaluation::final_evaluate::scores_hm_tree::read_stream32,
    general::set32::Set32,
    scorecast::{ais_bigrams::AISBigrams, scorecast::Scorecast},
    settings::READ_CALC_RATIO,
    solver::{
        best_solution::save_best_solution, config::SolverConfig, create_root::create_root,
        set_children::set_children, set_full_estimate::set_full_estimate,
        set_full_estimate2::set_full_estimate2,
        set_scorecast_base_scores::set_scorecast_base_scores,
    },
    state::State,
    util::{get_num_calc_workers, get_num_read_workers},
};
use gxhash::{HashSet, HashSetExt};
use tracing::{info, span, Level};

pub fn solver(config: &SolverConfig) {
    let threshold = config.threshold;
    let target_num_keys = config.target_num_keys;
    let directory = config.directory.as_str();
    let mut state: State;

    if let Some(progress_inner) = State::load(directory) {
        info!("Loaded progress from file");
        state = progress_inner;
        // The saved directory is where the state was first written, not where a copied state now lives
        state.directory = directory.to_string();
    } else {
        info!("No progress file found, starting fresh.");
        create_root(directory);
        state = State {
            layouts_to_eval: vec![vec![]],
            next_layouts: Vec::new(),
            layer: 0,
            nodes_created_layer_counter: AtomicUsize::new(0),
            total_nodes_created_counter: AtomicUsize::new(0),
            nodes_seen_layer_counter: AtomicUsize::new(0),
            total_nodes_seen_counter: AtomicUsize::new(0),
            total_elapsed_set_children: Duration::ZERO,
            scorecast: Scorecast::new(target_num_keys, Set32::EMPTY),
            ais_bigrams: AISBigrams::new(target_num_keys, config.bigram_excluded),
            seen: HashSet::new(),
            directory: directory.to_string(),
        };
    }

    // Create the static tree for the hm trie before starting the solver
    let hm_static_tree = read_stream32(&config.trie_path).unwrap_or_else(|e| {
        panic!(
            "Failed to read hm_static_tree from {}: {e}",
            config.trie_path
        )
    });

    let cpu_count = num_cpus::get();
    let num_read_workers = get_num_read_workers(cpu_count, READ_CALC_RATIO);
    let num_calc_workers = get_num_calc_workers(cpu_count, READ_CALC_RATIO);

    info!(
        "Starting solver with threshold: {}, target_num_keys: {}, num_read_workers: {}, num_calc_workers: {}",
        threshold, target_num_keys, num_read_workers, num_calc_workers
    );
    assert!(config.num_layers <= target_num_keys);
    while state.layer < config.num_layers {
        let layer = state.layer;
        let span_evaluate_layer = span!(Level::INFO, "evaluate_layer", 
            layer = layer,
            target_num_keys = target_num_keys,
            layouts_to_eval = ?state.layouts_to_eval);
        let _enter_layer = span_evaluate_layer.enter();
        info!(
            "layer {} with {} layouts to evaluate",
            layer,
            state.layouts_to_eval.len()
        );
        for layout_config in state.layouts_to_eval.clone().iter() {
            set_children(
                &layout_config,
                target_num_keys,
                &hm_static_tree,
                directory,
                threshold,
                &mut state,
            );
        }
        fence(std::sync::atomic::Ordering::Acquire);
        info!(
            nodes_seen_for_layer = state.nodes_seen_layer_counter.load(std::sync::atomic::Ordering::Relaxed),
            nodes_created_for_layer = state.nodes_created_layer_counter.load(std::sync::atomic::Ordering::Relaxed),
            total_nodes_created = state.total_nodes_created_counter.load(std::sync::atomic::Ordering::Relaxed),
            total_nodes_seen = state.total_nodes_seen_counter.load(std::sync::atomic::Ordering::Relaxed),
            elapsed_set_children_time = ?state.total_elapsed_set_children, layer_completed = layer, "Layer completed"
        );

        // The last layer has no keys left to place, so there is nothing to estimate (Scorecast::update asserts it).
        // Its nodes have no children, so they need no flags either.
        if layer + 1 < target_num_keys {
            // First, since the scorecast's base scores and the full estimate both add each node's AIS
            state.ais_bigrams.update_all(layer, threshold);
            update_scorecast(
                layer,
                threshold,
                &mut state.scorecast,
                &state.ais_bigrams,
                &state.next_layouts,
                &state.directory,
                &config.scorecast_dir,
            );
            let full_estimate_start = Instant::now();
            if config.use_full_estimate2 {
                let marks = set_full_estimate2(
                    &state.scorecast,
                    &state.ais_bigrams,
                    &state.next_layouts,
                    &state.directory,
                    threshold,
                    config.full_estimate_cache_bytes,
                );
                info!(layer, ?marks, "Pending marks for layer");
            } else {
                set_full_estimate(
                    &state.scorecast,
                    &state.ais_bigrams,
                    &state.next_layouts,
                    &state.directory,
                    threshold,
                );
            }
            info!(
                layer,
                use_full_estimate2 = config.use_full_estimate2,
                elapsed = ?full_estimate_start.elapsed(),
                "Full estimate done"
            );
        }
        state.layouts_to_eval = state.next_layouts.clone();
        state.next_layouts.clear();
        state.layer += 1;
        state
            .nodes_created_layer_counter
            .store(0, std::sync::atomic::Ordering::Relaxed);
        state
            .nodes_seen_layer_counter
            .store(0, std::sync::atomic::Ordering::Relaxed);
        state.save();
    }
    // `seen` has every layout on disk, and complete ones are in every layer, not just the last
    save_best_solution(
        directory,
        &state.seen,
        target_num_keys,
        state.layer >= target_num_keys,
    );
    info!(
        total_nodes_created = state
            .total_nodes_created_counter
            .load(std::sync::atomic::Ordering::Relaxed),
        total_nodes_seen = state
            .total_nodes_seen_counter
            .load(std::sync::atomic::Ordering::Relaxed),
        "Solver completed",
    );
}

/// Loads the layer's saved scorecast, or records the layer's nodes in it and updates it
fn update_scorecast(
    layer: usize,
    threshold: f32,
    scorecast: &mut Scorecast,
    ais_bigrams: &AISBigrams,
    layouts: &[Vec<usize>],
    directory: &str,
    scorecast_dir: &str,
) {
    let scorecast_path = format!("{}/scorecast_{}.bin", scorecast_dir, layer);
    if std::path::Path::new(&scorecast_path).exists() {
        match Scorecast::read(&scorecast_path) {
            Ok(loaded_scorecast) => {
                info!(layer = layer, "Loaded existing scorecast for layer");
                *scorecast = loaded_scorecast;
            }
            _ => {
                panic!("Failed to load existing scorecast");
            }
        }
    } else {
        info!(layer = layer, "No existing scorecast found, creating a new one");
        set_scorecast_base_scores(layer, scorecast, ais_bigrams, layouts, directory);
        // parallel, and can_drop: base scores are score + AIS, which can drop when a letter is added
        let times = scorecast.update(threshold, true, true);
        info!(
            layer,
            total = ?times.total,
            pad = ?times.pad,
            prep = ?times.prep,
            dfs = ?times.dfs,
            min_after = ?times.min_after,
            collect = ?times.collect,
            recorded = times.recorded,
            estimates = times.estimates,
            "Updated scorecast"
        );
        scorecast.save(&scorecast_path);
    }
}
