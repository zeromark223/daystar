//! Load test runs in the database (see loadtest::rundb):
//!
//!   cargo run -p loadtest --bin loadtest-runs        # recent runs
//!   cargo run -p loadtest --bin loadtest-runs 12     # the rows of run 12

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let pool = match daystar::db::pool_from_env(1, None) {
        Ok(Some(pool)) => pool,
        Ok(None) => {
            eprintln!("PGHOST is not set (see example.env)");
            std::process::exit(1);
        }
        Err(e) => {
            eprintln!("database: {e}");
            std::process::exit(1);
        }
    };
    let result = async {
        daystar::db::migrate(&pool).await?;
        match std::env::args().nth(1).and_then(|a| a.parse::<i64>().ok()) {
            Some(id) => loadtest::rundb::show_run(&pool, id).await,
            None => loadtest::rundb::list_runs(&pool).await,
        }
    };
    match result.await {
        Ok(text) => println!("{text}"),
        Err(e) => {
            eprintln!("database: {e}");
            std::process::exit(1);
        }
    }
}
