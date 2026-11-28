use t9_project::{
    testing::{
        envs::TestEnv,
        fixture::{generate, remove},
    },
    tracing::writer::init_tracing,
};

// cargo run --release --bin gen_test_data -- l1_20k [--force]
// cargo run --release --features tiny --bin gen_test_data -- tiny_l2   (only to look at a tiny run by hand)
fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let force = args.iter().any(|arg| arg == "--force");
    let Some(name) = args.iter().find(|arg| !arg.starts_with("--")) else {
        println!("usage: gen_test_data <env> [--force]\n");
        for env in TestEnv::all() {
            println!(
                "  {:<12} {:?}, {} of {} layers, {}",
                env.name, env.size, env.num_layers, env.target_num_keys, env.dict
            );
        }
        return;
    };
    let env = TestEnv::load(name);
    env.check_alphabet();
    if force {
        remove(&env);
    }
    let dir = env.data_dir();
    std::fs::create_dir_all(&dir).expect("Failed to create test data directory");
    init_tracing(&dir);
    generate(&env);
}
