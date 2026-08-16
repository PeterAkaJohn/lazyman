fn main() {
    std::panic::set_hook(Box::new(|_| {}));
    for seed in 0..10_000u64 {
        if std::panic::catch_unwind(|| { lazyman_core::sim::run(seed, 500); }).is_err() {
            let _ = std::panic::take_hook();
            std::panic::set_hook(Box::new(|i| println!("{i}")));
            println!("FIRST FAILING SEED: {seed}");
            lazyman_core::sim::run(seed, 500);
            return;
        }
    }
    println!("no failure");
}
