use t9_project::evaluation::make_trie::{make_trie, trie_path_for_dict};

// RUSTFLAGS="-C target-cpu=native" cargo run --release --bin make_trie -- word_freq_20000.json
fn main() {
    // Trie building logs its progress with info!, so print it to stdout
    tracing_subscriber::fmt()
        .with_max_level(tracing::Level::INFO)
        .init();
    let dict = std::env::args()
        .nth(1)
        .expect("usage: make_trie <dictionary.json>");
    make_trie(&dict);
    println!("Done: {}", trie_path_for_dict(&dict));
}
