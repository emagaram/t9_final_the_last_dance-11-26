# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## What this is

An **exact** solver (global minimum, not a heuristic) for the optimal T9-style keyboard: assign 27 letters (a–z + `'`) to `NUM_KEYS` keys so that word collisions, weighted by frequency, are minimized. It is a Rust layer-by-layer DP over partial layouts. The solution tree is paged to disk, and pruning uses an upper-bound threshold plus admissible lower bounds.

When run locally, a smaller word dictionary of 20k words is used but the full solver runs the 300k word dictionary on an EC2 instance with ~256GB of RAM and ~4TB of stroage.

### Abstract problem → code mapping

- Objects = letters. Buckets = keys.
- A **conditional** is "groups G1..Gr each lie entirely within one key → add w". You get one per pair of same-length words (w_i more frequent than w_j):
  1. Pair up the letters at each position.
  2. Merge those pairs with union-find (`union_find::connected_groups`) to get the groups.
  3. If every group is co-located, the two words share a digit sequence, and the penalty is `freq(w_j)`.
- Built in `scores_hm_tree::gen_hm_vec` (O(n²) pairs per word-length group).
- Conditionals are bucketed by the **union of their letters** (`Set32`) and stored as one static trie per union: `hm_static_tree: HashMap<Set32, StaticTrie32>`.
  - Trie edges are the groups, in canonical order.
  - `get_intersection_score32` walks the trie. A group matches if it is a subset of the key that holds the group's lowest letter.
- Reference brute-force scorer: `evaluation/evaluate.rs` (`evaluate_arr*`). Each word adds `freq × (number of earlier, more-frequent words with the same digit sequence)`. Letters not on any key count as singleton keys. Tests compare the DP against this.

## Commands

```bash
cargo build --release
cargo run --release                     # runs the solver; SolverConfig::from_settings() builds its config from the consts in src/settings.rs (no CLI args)
cargo run --profile dev-opt             # opt-level 3 + debug_assertions (enables invariant checks in hot loops)
cargo test --lib nodes::predecessor     # run one module's tests (or pass a single test name)
RUSTFLAGS="-Awarnings" cargo test --release <test_name> -- --nocapture   # convention used in test comments; changing RUSTFLAGS forces a full rebuild
cargo bench --bench micromap            # criterion benches: micromap, count_vs_count_ones, process_tasks, compression
```

Tests read data files relative to the repo root (`word_freq_*.json`, `test_data/`).

Run targeted tests, not the whole suite.

## Testing environments

Each env is a folder in `test_envs/`: a committed `env.toml` (alphabet, dictionary, keys, layers, threshold, known layout, local or EC2) and usually its `dict.json`, plus the generated, gitignored `data/`. `src/testing/` loads them (`envs.rs`), generates and loads their test data (`fixture.rs`) and checks solver output against independent references (`checks.rs`):
- the brute-force `evaluate_arr` for node scores
- `brute_force_bigram_scores` for each 2-letter key's interaction scores (`PathScores::bigram_totals`), rebuilt from the colliding word pairs with `final_evaluate_bigrams`' rule: each collision split equally among the 2-letter parts it uses (see the AIS term under *Pruning bounds*)
- every partition of a tiny alphabet
- a known-good layout

- **The alphabet is the only compile-time knob.** `globals::ALPHABET` is the 27 letters, or `abcdef` with `--features tiny`, and `NUM_LETTERS = ALPHABET.len()`. Everything else (dictionary, trie, threshold, `target_num_keys`, layers to run, directories) comes from `env.toml` and becomes a runtime `SolverConfig` (`TestEnv::solver_config`).
- **`--features tiny` only works with `--test env_tiny`.** The library's unit tests assume 27 letters and some don't compile with 6. Integration tests don't build them.

| env | build | dict | keys | layers | test data |
|---|---|---|---|---|---|
| `tiny_l1`, `tiny_l2` | `--features tiny` | 5 words, scores and bigram scores hand-checked | 2 | 1, 2 (complete) | none: solved fresh in a tempdir per test |
| `tiny_random` | `--features tiny` | 40 seeded random words | 3 | 3 (complete) | none |
| `tiny_excluded` | `--features tiny` | tiny_random's words plus ac, bd; `f` excluded from the AIS bigrams, so both kinds of missing bigram bound happen | 3 | 3 (complete) | none |
| `l1_20k` | default | `word_freq_20000.json`, threshold = best_10.txt's 20k layout + ε | 10 | 1 | `data/`, EC2 (tests are `#[ignore]`) |
| `l2_20k` | default | same | 10 | 2 | `data/`, EC2 (tests are `#[ignore]`) |

The 20k envs are EC2-only: at 27 letters each scorecast thread allocates 512 MB, and a 16 GB laptop gets OOM-killed or swaps for hours. `Scorecast` caps its thread count to what fits in available memory, which gives the same result with fewer threads.

```bash
cargo test --profile dev-opt --features tiny --test env_tiny        # hand-checked + brute force, ~1 s
cargo run --release --bin gen_test_data                              # lists the envs
cargo run --release --bin gen_test_data -- l1_20k [--force]          # on EC2: writes test_envs/l1_20k/data/; resumes if interrupted
cargo test --release --test env_fixtures -- --ignored                # on EC2; fails with the generate command if test data is missing
```

- `data/`: `trie.bin`, `L0..L{n}/`, `progress_L{k}.bin` (the state after layer k), `scorecasts/`, logs and `manifest.json`. The manifest is written last, so a `data/` without it is unfinished. It stores the `env.toml` and a hash of the dictionary, and `fixture::load` fails if either changed since (comments don't count).
- `Fixture::replay(n)` reruns layer n with the current code from `progress_L{n-1}.bin`, with symlinks to the earlier layers and a recomputed scorecast. The tests compare the result to the stored layer. **After an intended behavior change, regenerate with `--force`.**
- Tests that run the solver take `fixture::solver_lock()`, so they run one at a time.
- To add an env, add a folder with an `env.toml` (copy one; unknown keys are rejected). A new alphabet needs another `cfg` arm in `globals.rs`.

## Core representations

- **`Set32`** (`general/set32.rs`) is a bitset of letters. Letter indices are **reversed**: `'`=0, z=1 … a=26, so `a` is the high bit.
  - Use `create_set32_str!("abc")`, `create_set32s_vec!("abc,de")` and `create_word!("the")` in tests.
  - Use `set32s_to_string` for debugging.
- **Path / `KeyPath`**: a partial layout, i.e. `Vec<Set32>` of keys with ≥2 letters each. Singletons are implicit and never stored.
  - Keys are kept in canonical order, sorted descending by `util::compare_letters` (popcount, then raw u32).
  - `key_set` = the union of all keys.
  - `value: u128` = an order-independent base-27 ID of the partition. It is the lookup key for predecessor scores.
- **Layout**: non-increasing key lengths, e.g. `[4,3,3,2]`. Its length is the number of multi-letter keys.
  - Layer n of the solver creates layouts of length n+1, stored under `L{n+1}/`.
- **Combo set**: the `Set32` of letters a node uses (= `key_set`). Node files are bucketed by combo set.
- **`StandardNode`** fields:
  - `path`
  - `score`
  - `score_by_letter_count: Vec<f32>`, where index k-2 = the penalty from conditionals involving exactly k distinct letters
  - `is_valid_set` / `is_valid` flags (written by the full-estimate pass)

## Solver data flow (`solver/solver.rs`)

1. **Startup** (`main.rs`):
   - If `RESET_DIR`, delete `ITERATION_ID/`.
   - Init tracing (`ITERATION_ID/solver.log`, `info.log`).
   - Load `State` from `ITERATION_ID/progress.bin`. If it doesn't exist, `create_root` writes the empty root node and the state starts at `layouts_to_eval = [[]]`.
   - Load the criteria trie from `config.trie_path` (`HM_TRIE` in production).
2. **For each layer, for each base layout: `set_children`** (`solver/set_children.rs`). Loop `key_len` over `2..=get_max_key_length` (which keeps layouts non-increasing) and build `full_layout = base + [key_len]`:
   1. Skip the layout if it is in `state.seen`. Otherwise delete any partial directory left by a crash.
   2. Find the predecessor layouts with `get_predecessor_layouts`: for each distinct run, shrink one key by 1, or drop it if it has 2 letters. All of their metadata must exist on disk; otherwise `break`.
   3. Generate every C(27, Σlayout) target combo set and send them in `READ_BATCH_SIZE` chunks to the **read workers** (`nodes/reader.rs::new_process_tasks`).
   4. The read workers `pread` the predecessor chunks for the target's minus-1 subsets (minus-2 when a 2-key was dropped). Nodes marked invalid are skipped.
      - Every predecessor fills `predecessors_map` (`u128 → score_by_letter_count`).
      - The **last** predecessor (the last key shrunk or dropped) supplies `base_nodes` to extend.
   5. The **calc workers** run on each base node:
      1. `get_full_path_from_predecessor` adds the missing letter to the last key, or appends a new 2-key. It rejects non-canonical results; this is the symmetry breaking that generates each partition once.
      2. `final_evaluate` scores the node.
      3. The node is dropped if the evaluation returns `None` or `score > threshold`.
      4. `scorecast.update_current_base_scores(key_set, score)` records the minimum score per letter set.
   6. One **writer thread** (`nodes/writer.rs`) appends a bincode chunk per combo set to the layout's `.bin`. Once every worker has finished (`solver/pipeline.rs::run_pipeline` returns), `set_children` writes `metadata.bin` (combo set → byte range) by atomic rename.
      - If the layout produced no nodes, `break`; larger `key_len` would need those nodes as predecessors.
   7. Push the layout to `next_layouts` and `seen`, then call `state.save()`. This per-layout save is what makes runs resumable.
3. **`update_scorecast`** (skipped on the last layer, which has no keys left to estimate): load `{config.scorecast_dir}/scorecast_{layer}.bin` if it exists. Otherwise run `Scorecast::update(threshold)` and save the result.
4. **`set_full_estimate`** (`solver/set_full_estimate.rs`, skipped on the last layer, whose nodes have no children) goes over `next_layouts` in descending letter-sum order, so parents come first. It rewrites every node **in place** with `is_valid_set = true`. A node gets `is_valid` if either:
   - some valid same-layer parent (the same path with one more letter on some key) exists, or
   - `score + ais_bigrams.get_path_score(path) + scorecast.get_score_target_num_keys(key_set) < threshold`. The AIS term covers collisions between the node's own bigrams and the keys still to place; neither the node's score nor the scorecast's pieces count those. It logs the average of 100 × AIS / (that sum) over the nodes it checks.
   - A node with no estimate is invalid unless it has a valid parent. The scorecast only writes covers that sum to at most the threshold, so a missing estimate means every cover of the unused letters is over it.
   - So is a node the AIS rules out (`get_path_score` returns None). A bigram with no bound rules its node out when its scorecast was updated and the node's unused, non-excluded letters can fill the keys left: then every layout with the node's keys puts that bigram over the threshold. With fewer letters than keys, some keys can hold only excluded letters, so the bigram adds 0. `set_scorecast_base_scores` skips ruled-out nodes. Both log `nodes_ruled_out`.
   - With `USE_FULL_ESTIMATE2`, `solver/set_full_estimate2.rs` computes the same flags in reverse: each valid node marks its same-layer children (one letter fewer). Marks wait in memory (`solver/pending_marks.rs`) until the child chunk is evaluated. If the marks that can be flushed exceed `FULL_ESTIMATE_CACHE_BYTES`, the workers freeze and those marks are written to disk.
5. Set `layouts_to_eval = next_layouts`, increment `layer`, and `state.save()`. Repeat while `layer < config.num_layers` (`target_num_keys` in production). A later call with a higher `num_layers` resumes from `progress.bin`.
6. **`save_best_solution`** (`solver/best_solution.rs`) runs after the loop, on every call. It writes the lowest-scoring complete layout to `{directory}/best.json`.
   - A layout is complete when `len + (NUM_LETTERS − Σlayout) == target_num_keys` (`solver::util::is_complete_layout`), because unused letters are single-letter keys. Complete layouts are in **every layer**, e.g. 9 keys on 26 letters in `L9` and `[18]` in `L1`, and `get_max_key_length` gives them no children. So it searches all complete layouts in `state.seen`, not just the last layer.
   - It reads those files one chunk at a time. Ties go to the lowest `PartitionId`. `all_layers_done` is false after a partial run (`num_layers < target_num_keys`), where a later layer may still beat the result.
   - If every layer ran and no complete layout exists, it warns that the threshold is below the optimum.

### Scoring DP (`evaluation/final_evaluate/final_evaluate.rs`)

For path P with |P| letters:
- Sum `score_by_letter_count` over all "P minus one letter" sub-paths (`all_paths_minus_one`). Removing a letter from a 2-key yields the remaining path twice.
- Divide bucket k by `|P| − k`. A conditional on k letters appears in exactly that many sub-paths.
- Get the |P|-letter bucket fresh from `get_intersection_score32` on `hm_static_tree[key_set]`.
- `final_evaluate_bigrams` (what `set_children` runs) does the same on `PathScores`, which also keeps each 2-letter key's share of the interactions between keys, per letter count. The |P|-letter interactions are split equally among P's 2-letter keys (see the AIS term below).

**Invariant**: every minus-one sub-path must be present in `predecessors_map`, or the node is dropped (`None`). So pruning a node implicitly prunes everything built on it. This is why `set_full_estimate` keeps nodes that have a valid parent.

### Pruning bounds

- **Upper bound**: `THRESHOLD_20K` in `settings.rs`, the best known layout score (from the genetic algorithm / `best_10.txt`) + `EPSILON`.
  - It must be ≥ the true optimum. If it is too low, layers come back empty (see the "FAILED" note in `settings.rs`).
- **Lower bound** (`scorecast/scorecast.rs`):
  - `pathkey_scores_by_layer[i]` = the minimum score per letter set over nodes with i+1 keys, padded with singleton letters.
  - `build_hm_par_from_base_scores` combines disjoint letter sets into "min cost to cover set S with k remaining keys". This is admissible because penalties are non-negative and additive.
  - Its DFS visits a set's children (the set plus one later letter) after the set, and passes them a candidate list cut early. The main scorecast's values are score + AIS, which can be lower for a set than for the same set minus a letter, so it runs with `can_drop = true`:
    - each set cuts the list it passes on with `min_after_table`, the lowest value among the sets visited after it, instead of its own value
    - the DFS also walks through sets with no value (over the threshold in the previous round) when a later set has one
  - The AIS bigram scorecasts also run with `can_drop = true`. Their values are plain collision scores, but ruling a node out on a missing bound needs the DFS to find every cover, so it doesn't rely on those never dropping. `estimate_dfs_matches_brute_force` checks both modes against every pair of sets.
  - Each rayon thread allocates a dense `vec![f32; 1<<27]` (512 MB), so memory scales with `SCORECAST_THREAD_NUMS`. The dense tables cover the sets up to the highest letter in `letters`, which is `a` (the top bit) in the solver. Tests use letters at the end of the alphabet (low bits), so theirs have a few hundred entries. `can_drop` adds one more 512 MB table per DFS round, shared by the threads. A bigram update holds up to 3, so `AISBigrams::update_all` caps its threads to what fits in available memory.
- **AIS term** (`scorecast/ais_bigrams.rs`): one scorecast per bigram, bounding the collisions between that bigram and the keys still to place. `get_path_score` adds them up over every 2-letter subset of every key. `set_full_estimate` adds it to the node's score, and `set_scorecast_base_scores` records score + AIS.
  - Each conditional's weight is split equally among its 2-letter parts: the keys it uses exactly 2 letters of, counting pairs inside bigger keys (`ab` in `abc`). This is **uniform cost partitioning**. One conditional's shares add up to its weight, so adding up the bigram bounds never counts a collision twice. The split is even because each bigram's bound is a minimum over arrangements of the other letters. The old rule gave the whole weight to the alphabetically first part, so a late-letter bigram could never get credit for a collision with an earlier pair, and nodes whose placed letters were late got almost no AIS.
  - The share is set in the path whose letters are exactly the conditional's letters. There every key it uses is whole, so `final_evaluate_bigrams` divides the trie's score by the number of 2-letter keys. Bigger paths get the same share from their sub-paths, which keeps the |P| − k division right. Parts with 3+ letters get no share, since no bigram's AIS could use it.
  - A node's `path_scores.by_bigram` keeps only its 2-letter keys' shares. The references (`path_scores_from_conditionals`, `brute_force_bigram_scores`) still divide by every 2-letter part, including pairs inside bigger keys, or they disagree with the DP (`test_final_evaluate_bigrams_pair_in_bigger_key`).

## On-disk layout

```
hm_trie32_20000.bin                         # prebuilt criteria trie (cwd-relative, gitignored)
scorecasts/scorecast_{layer}.bin            # cwd-relative, NOT under ITERATION_ID
{ITERATION_ID}/progress.bin                 # bincode State, atomic temp-file + rename
{ITERATION_ID}/best.json                    # best complete layout: score, all keys incl. single letters, layer
{ITERATION_ID}/L{n}/standard/{4_3_2}/{4_3_2}.bin   # concatenated bincode Vec<StandardNode> chunks
{ITERATION_ID}/L{n}/standard/{4_3_2}/metadata.bin  # HashMap<Set32 combo set, {start, len_bytes}>
```

Reads use `pread` (`nix`/`libc`), so the solver is Unix-only. Workers split as `cpu − 3` cores, `READ_CALC_RATIO : 1` readers to calc workers (`util::get_num_*_workers`).

## Gotchas

- **`RESET_DIR = true` wipes `ITERATION_ID/` on every start.** Set it to `false` to resume a run.
- **`scorecasts/` is not cleared by `RESET_DIR`.** A stale `scorecast_{layer}.bin` is silently loaded. Delete it when you change the threshold, dictionary or `NUM_KEYS`. One built with a lower threshold is missing estimates for covers between the two thresholds, and a missing estimate prunes the node.
- **Changing how `final_evaluate_bigrams` splits interactions changes the stored `path_scores` and every AIS bound.** Delete `scorecasts/` and regenerate the fixtures with `--force`.
- **The production trie path is `HM_TRIE`**, and `SOLVER_DICT` is unused. To change the dictionary, regenerate the trie with `cargo run --release --bin make_trie -- DICT.json` (or `make_trie_at`) and update `HM_TRIE`. The solver panics if the trie is missing.
- **`set_full_estimate` re-encodes node chunks at their original offset**, so a node's encoded size must not change. That's why the flags are two `bool`s rather than `Option<bool>`. Don't add variable-width fields that it mutates.
- **Path construction must keep canonical key order.** Trie edge lookup is a binary search and symmetry breaking relies on that order. The `#[cfg(debug_assertions)]` checks in `set_children` catch violations (run with `--profile dev-opt`).
- **Not on the solver path:**
  - `genetic/`: an offline GA used to find thresholds
  - `scorecast_old.rs`, `src/scratch/`, `scratch/*.py`: experiments and dictionary generation
  - `aws_save.rs`: S3 upload; `SAVE_TO_S3` is unused
  - `compression/`
- **Dictionaries** are `word_freq_*.json` files mapping word → frequency. They may only contain `a–z` and `'`; `ASCII_CODE_TO_INDEX` panics on any other character.
