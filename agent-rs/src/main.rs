mod client;
mod config;
mod error;
mod image_opt;
mod models;
mod providers;
mod runner;
mod telemetry;
mod upload;

use config::AgentConfig;
use runner::AgentRunner;

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let cfg = match AgentConfig::from_env() {
        Ok(c) => c,
        Err(err) => {
            eprintln!("Worker startup failed: {err}");
            std::process::exit(2);
        }
    };

    let runner = match AgentRunner::new(cfg) {
        Ok(r) => r,
        Err(err) => {
            eprintln!("Worker initialization failed: {err}");
            std::process::exit(2);
        }
    };

    runner.run().await;
}
