use std::{
    fs,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};

use crate::{
    create_set32_str,
    globals::{ALPHABET, TINY_ALPHABET},
    settings::{FULL_ESTIMATE_CACHE_BYTES, USE_FULL_ESTIMATE2},
    solver::config::SolverConfig,
};

/// One folder per env: its `env.toml`, usually its `dict.json`, and the generated `data/`
pub const ENVS_DIR: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/test_envs");
const CONFIG: &str = "env.toml";

/// Where the test data is generated. Tests for `Ec2` envs are `#[ignore]`d, so a local `cargo test` doesn't need it.
/// At 27 letters every scorecast thread allocates 512 MB, which a 16 GB laptop can't finish in reasonable time.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Size {
    Local,
    Ec2,
}

/// A named solver run, read from `test_envs/{name}/env.toml`: which alphabet it needs, the dictionary and how far to
/// solve
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TestEnv {
    /// The folder's name
    #[serde(skip)]
    pub name: String,
    #[serde(skip)]
    pub dir: PathBuf,
    /// Must be the alphabet this build was compiled with (`--features tiny` or not)
    pub alphabet: String,
    /// A `word_freq_*.json`-style file, relative to the env's folder
    pub dict: String,
    pub target_num_keys: usize,
    /// At most `target_num_keys`; equal is a complete solve
    pub num_layers: usize,
    /// `inf` prunes nothing
    pub threshold: f32,
    #[serde(default)]
    pub bigram_excluded: String,
    /// Comma-separated keys scoring at most `threshold`, so all of its sub-layouts must survive
    #[serde(default)]
    pub known_layout: Option<String>,
    pub size: Size,
}

impl TestEnv {
    /// Panics if `test_envs/{name}/env.toml` is missing or invalid
    pub fn load(name: &str) -> TestEnv {
        let dir = Path::new(ENVS_DIR).join(name);
        let path = dir.join(CONFIG);
        let text = fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("No env {name}: can't read {}: {e}", path.display()));
        let mut env =
            Self::parse(&text).unwrap_or_else(|e| panic!("Invalid {}: {e}", path.display()));
        env.name = name.to_string();
        env.dir = dir;
        assert!(
            env.num_layers <= env.target_num_keys,
            "{name}: num_layers is over target_num_keys"
        );
        env
    }

    /// An `env.toml`, without the `name` and `dir` that come from its folder
    pub fn parse(toml_text: &str) -> Result<TestEnv, toml::de::Error> {
        toml::from_str(toml_text)
    }

    /// Every folder in `test_envs/` with an `env.toml`, by name
    pub fn all() -> Vec<TestEnv> {
        let mut names: Vec<String> = fs::read_dir(ENVS_DIR)
            .expect("Failed to read test_envs/")
            .map(|entry| entry.unwrap().path())
            .filter(|dir| dir.join(CONFIG).exists())
            .map(|dir| dir.file_name().unwrap().to_str().unwrap().to_string())
            .collect();
        names.sort();
        names.iter().map(|name| Self::load(name)).collect()
    }

    pub fn config_path(&self) -> PathBuf {
        self.dir.join(CONFIG)
    }

    /// The generated test data (gitignored)
    pub fn data_dir(&self) -> PathBuf {
        self.dir.join("data")
    }

    pub fn dict_path(&self) -> PathBuf {
        self.dir.join(&self.dict)
    }

    /// Panics unless this build has the env's alphabet
    pub fn check_alphabet(&self) {
        let feature = if self.alphabet == TINY_ALPHABET {
            "with"
        } else {
            "without"
        };
        assert_eq!(
            ALPHABET, self.alphabet,
            "{} needs the alphabet {:?}: build {feature} `--features tiny`",
            self.name, self.alphabet
        );
    }

    pub fn solver_config(&self, dir: &Path, trie_path: &Path, num_layers: usize) -> SolverConfig {
        SolverConfig {
            directory: path_str(dir),
            trie_path: path_str(trie_path),
            scorecast_dir: path_str(&dir.join("scorecasts")),
            threshold: self.threshold,
            target_num_keys: self.target_num_keys,
            num_layers,
            bigram_excluded: create_set32_str!(self.bigram_excluded),
            use_full_estimate2: USE_FULL_ESTIMATE2,
            full_estimate_cache_bytes: FULL_ESTIMATE_CACHE_BYTES,
        }
    }
}

fn path_str(path: &Path) -> String {
    path.to_str().expect("Path is not UTF-8").to_string()
}
