use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
    sync::{Mutex, MutexGuard},
};

use serde_json::{json, Value};
use tempfile::TempDir;

use crate::{
    evaluation::make_trie::make_trie_at, globals::TINY_ALPHABET,
    scorecast::ais_bigrams::AISBigrams, settings::USE_FULL_ESTIMATE2, solver::solver::solver,
    state::StateSerialized, testing::envs::TestEnv,
};

/// Written last, so test data without it is unfinished
const MANIFEST: &str = "manifest.json";
const TRIE: &str = "trie.bin";

/// State after `layer` layers, which a replay of the next layer starts from
fn progress_snapshot(dir: &Path, layer: usize) -> PathBuf {
    dir.join(format!("progress_L{layer}.bin"))
}

static SOLVER_LOCK: Mutex<()> = Mutex::new(());

/// One solver run at a time: each uses every core, and at 27 letters a scorecast update allocates 512 MB per thread
pub fn solver_lock() -> MutexGuard<'static, ()> {
    SOLVER_LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// FNV-1a, which unlike the std hashers is the same on every machine and Rust version
fn fnv1a(bytes: &[u8]) -> String {
    let hash = bytes.iter().fold(0xcbf29ce484222325u64, |hash, &byte| {
        (hash ^ byte as u64).wrapping_mul(0x100000001b3)
    });
    format!("{hash:016x}")
}

fn dict_hash(env: &TestEnv) -> String {
    let bytes = fs::read(env.dict_path())
        .unwrap_or_else(|e| panic!("Can't read {}: {e}", env.dict_path().display()));
    fnv1a(&bytes)
}

/// Deletes the env's test data, finished or not
pub fn remove(env: &TestEnv) {
    let dir = env.data_dir();
    if dir.exists() {
        fs::remove_dir_all(&dir).expect("Failed to remove old test data");
    }
}

/// Writes the env's `data/`: the trie, every layer, the state after each layer and the scorecasts. An unfinished
/// run picks up where it stopped, and finished test data is left alone (`remove` it to regenerate).
pub fn generate(env: &TestEnv) {
    env.check_alphabet();
    let dir = env.data_dir();
    if dir.join(MANIFEST).exists() {
        println!("{} already exists; pass --force to regenerate it", dir.display());
        return;
    }
    fs::create_dir_all(&dir).expect("Failed to create test data directory");

    let trie = dir.join(TRIE);
    if !trie.exists() {
        make_trie_at(env.dict_path().to_str().unwrap(), trie.to_str().unwrap());
    }
    for layer in 1..=env.num_layers {
        let snapshot = progress_snapshot(&dir, layer);
        if snapshot.exists() {
            continue;
        }
        println!("{}: layer {layer} of {}", env.name, env.num_layers);
        // Resumes from progress.bin and stops after this layer
        solver(&env.solver_config(&dir, &trie, layer));
        fs::copy(dir.join("progress.bin"), snapshot).expect("Failed to save progress snapshot");
    }

    let manifest = json!({
        "env_toml": fs::read_to_string(env.config_path()).unwrap(),
        "dict_fnv1a": dict_hash(env),
        "git_rev": git_rev(),
        "use_full_estimate2": USE_FULL_ESTIMATE2,
        "generated_at": chrono::Local::now().to_rfc3339(),
    });
    fs::write(
        dir.join(MANIFEST),
        serde_json::to_string_pretty(&manifest).unwrap(),
    )
    .expect("Failed to write manifest");
    println!("{} done", dir.display());
}

fn git_rev() -> String {
    let git = |args: &[&str]| {
        Command::new("git")
            .args(args)
            .current_dir(env!("CARGO_MANIFEST_DIR"))
            .output()
            .ok()
            .map(|out| String::from_utf8_lossy(&out.stdout).trim().to_string())
    };
    let Some(rev) = git(&["rev-parse", "--short", "HEAD"]) else {
        return "unknown".to_string();
    };
    let dirty = git(&["status", "--porcelain"]).is_some_and(|status| !status.is_empty());
    if dirty {
        format!("{rev}-dirty")
    } else {
        rev
    }
}

/// Generated test data for one env
pub struct Fixture {
    pub env: TestEnv,
    /// The env's `data/`
    pub dir: PathBuf,
}

/// Panics with the command to run when the env's test data is missing or unfinished, or its `env.toml` settings or
/// dictionary changed since it was generated (comments don't count)
pub fn load(env: &TestEnv) -> Fixture {
    env.check_alphabet();
    let dir = env.data_dir();
    let features = if env.alphabet == TINY_ALPHABET {
        " --features tiny"
    } else {
        ""
    };
    let command = format!("cargo run --release{features} --bin gen_test_data -- {}", env.name);
    let Ok(text) = fs::read_to_string(dir.join(MANIFEST)) else {
        panic!(
            "No finished test data for {} in {}. Generate it with `{command}`",
            env.name,
            dir.display()
        );
    };
    let manifest: Value = serde_json::from_str(&text).expect("Invalid manifest");
    let generated_with = TestEnv::parse(manifest["env_toml"].as_str().unwrap())
        .expect("Invalid env.toml in manifest");
    let current = TestEnv::parse(&fs::read_to_string(env.config_path()).unwrap()).unwrap();
    assert_eq!(
        generated_with, current,
        "{}'s env.toml changed since its test data was generated. Regenerate it with `{command} --force`",
        env.name
    );
    assert_eq!(
        manifest["dict_fnv1a"].as_str(),
        Some(dict_hash(env).as_str()),
        "{}'s dictionary changed since its test data was generated. Regenerate it with `{command} --force`",
        env.name
    );
    Fixture {
        env: env.clone(),
        dir,
    }
}

impl Fixture {
    pub fn trie_path(&self) -> PathBuf {
        self.dir.join(TRIE)
    }

    /// The scorecast that set the `is_valid` flags of layer `layer` (1-based)
    pub fn scorecast_path(&self, layer: usize) -> PathBuf {
        self.dir.join(format!("scorecasts/scorecast_{}.bin", layer - 1))
    }

    /// The AIS bounds that set the `is_valid` flags of layer `layer` (1-based), from the state saved after it
    pub fn ais_bigrams(&self, layer: usize) -> AISBigrams {
        let file = fs::File::open(progress_snapshot(&self.dir, layer))
            .expect("Failed to open progress snapshot");
        let state: StateSerialized = bincode::decode_from_std_read(
            &mut std::io::BufReader::new(file),
            bincode::config::standard(),
        )
        .expect("Failed to decode progress snapshot");
        state.ais_bigrams
    }

    /// Reruns layer `layer` (1-based: the one that writes `L{layer}`) with the current code, starting from the
    /// state the fixture had before it. Earlier layers are symlinks into the fixture, which the solver only reads;
    /// the scorecast is recomputed.
    pub fn replay(&self, layer: usize) -> TempDir {
        assert!((1..=self.env.num_layers).contains(&layer));
        let replay = tempfile::tempdir().expect("Failed to create replay directory");
        // Layer 1 starts from scratch, and its root would be written through a symlink into the fixture
        if layer > 1 {
            for earlier in 0..layer {
                let name = format!("L{earlier}");
                std::os::unix::fs::symlink(self.dir.join(&name), replay.path().join(&name))
                    .expect("Failed to link earlier layer");
            }
            fs::copy(
                progress_snapshot(&self.dir, layer - 1),
                replay.path().join("progress.bin"),
            )
            .expect("Failed to copy progress snapshot");
        }
        let config = self
            .env
            .solver_config(replay.path(), &self.trie_path(), layer);
        let _lock = solver_lock();
        solver(&config);
        replay
    }
}

/// Solves `env` from scratch in a temporary directory, for envs small enough to need no test data. The current code
/// always produces it, so it can't go stale.
pub fn run_fresh(env: &TestEnv, threshold: f32) -> TempDir {
    env.check_alphabet();
    let dir = tempfile::tempdir().expect("Failed to create run directory");
    let trie = dir.path().join(TRIE);
    make_trie_at(env.dict_path().to_str().unwrap(), trie.to_str().unwrap());
    let mut config = env.solver_config(dir.path(), &trie, env.num_layers);
    config.threshold = threshold;
    let _lock = solver_lock();
    solver(&config);
    dir
}
