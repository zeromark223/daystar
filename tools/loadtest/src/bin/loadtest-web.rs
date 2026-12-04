//! The load test's web UI (see loadtest::web):
//!
//!   LOADTEST_TOKEN=… cargo run --release -p loadtest --bin loadtest-web

fn main() {
    // Before any thread starts: set_var is only safe then.
    unsafe { daystar::dotenv::load() };
    let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().expect("tokio runtime");
    if let Err(e) = runtime.block_on(loadtest::web::serve()) {
        eprintln!("loadtest-web: {e}");
        std::process::exit(1);
    }
}
