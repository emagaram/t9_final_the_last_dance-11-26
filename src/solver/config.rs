use crate::{
    create_set32_str,
    general::set32::Set32,
    settings::{
        AIS_BIGRAM_EXCLUDED_CHARS, FULL_ESTIMATE_CACHE_BYTES, HM_TRIE, ITERATION_ID, NUM_KEYS,
        THRESHOLD, USE_FULL_ESTIMATE2,
    },
};

/// Everything a solver run reads, so tests and the test data generator can run it in their own directories
#[derive(Debug, Clone)]
pub struct SolverConfig {
    /// Node files and `progress.bin`
    pub directory: String,
    pub trie_path: String,
    /// Holds `scorecast_{layer}.bin`; an existing one is loaded instead of recomputed
    pub scorecast_dir: String,
    pub threshold: f32,
    pub target_num_keys: usize,
    /// Stop once this many layers are done. A later run with a higher value resumes from `progress.bin`.
    pub num_layers: usize,
    pub bigram_excluded: Set32,
    pub use_full_estimate2: bool,
    pub full_estimate_cache_bytes: usize,
}

impl SolverConfig {
    /// The production run, from `settings.rs`
    pub fn from_settings() -> Self {
        Self {
            directory: ITERATION_ID.to_string(),
            trie_path: HM_TRIE.to_string(),
            scorecast_dir: "scorecasts".to_string(),
            threshold: THRESHOLD,
            target_num_keys: NUM_KEYS,
            num_layers: NUM_KEYS,
            bigram_excluded: create_set32_str!(AIS_BIGRAM_EXCLUDED_CHARS),
            use_full_estimate2: USE_FULL_ESTIMATE2,
            full_estimate_cache_bytes: FULL_ESTIMATE_CACHE_BYTES,
        }
    }
}
