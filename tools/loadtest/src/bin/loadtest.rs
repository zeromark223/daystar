//! The load test from the command line: ramps up bot players in steps and
//! reports whether each step stays healthy.
//!
//!   cargo run --release -p loadtest -- --steps 100,200,400 --room-size 20
//!   cargo run --release -p loadtest -- --target https://meet.example.com --steps 200,500
//!
//! Run with --help for the options. Ctrl+C stops the run cleanly (summary, CSV
//! and database closed); a second one quits at once.

use loadtest::options::{UsageError, parse_options, usage};
use loadtest::run::{Console, run};
use std::sync::Arc;

fn main() {
    // Before any thread starts: set_var is only safe then.
    unsafe { daystar::dotenv::load() };
    let args: Vec<String> = std::env::args().skip(1).collect();
    let opts = match parse_options(&args, true) {
        Ok(o) => o,
        Err(UsageError(message)) => {
            eprintln!("loadtest: {message}\n\n{}", usage());
            std::process::exit(2);
        }
    };
    let mut builder = tokio::runtime::Builder::new_multi_thread();
    if opts.workers > 0 {
        builder.worker_threads(opts.workers);
    }
    let runtime = builder.enable_all().build().expect("tokio runtime");
    let (stop_tx, stop) = tokio::sync::watch::channel(false);
    runtime.spawn(async move {
        while tokio::signal::ctrl_c().await.is_ok() {
            if *stop_tx.borrow() {
                std::process::exit(130);
            }
            println!("\nStopping… (Ctrl+C again to quit now)");
            let _ = stop_tx.send(true);
        }
    });
    let result = runtime.block_on(run(opts, Arc::new(Console), stop));
    runtime.shutdown_timeout(std::time::Duration::from_secs(2));
    match result {
        Ok(_) => std::process::exit(0),
        Err(message) => {
            eprintln!("loadtest: {message}");
            std::process::exit(2);
        }
    }
}
