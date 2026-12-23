use std::collections::HashMap;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let mode = std::env::var("WASMCORE_MODE").unwrap_or_else(|_| "unset".to_owned());

    let start = Instant::now();
    let mut map = HashMap::new();
    map.insert("alpha", 1);
    map.insert("beta", 2);
    let sum: i32 = map.values().sum();

    let now_ns = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let elapsed_ns = start.elapsed().as_nanos();

    let fs_denied = std::fs::File::open("secret.txt").is_err();

    println!("args={}", args.join(","));
    println!("env={mode}");
    println!("map_sum={sum}");
    println!("realtime_positive={}", now_ns > 0);
    println!("monotonic_ok={}", start.elapsed().as_nanos() >= elapsed_ns);
    println!("fs_denied={fs_denied}");
    eprintln!("stderr_ok=true");

    if let Some(code_str) = std::env::var("WASMCORE_EXIT_CODE").ok() {
        let code: i32 = code_str.parse().unwrap_or(1);
        std::process::exit(code);
    }
}
