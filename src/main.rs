mod processor;
mod s3_client;
mod worker;
mod wind_api;
mod graph_plotter;
mod html_report;
mod pdf_generator;

use anyhow::Result;
use tracing_subscriber;
use worker::Worker;

#[tokio::main]
async fn main() -> Result<()> {
    println!("Listening\n");
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .init();

    let worker = Worker::new().await?;
    
    tokio::select! {
        res = worker.start() => res,
        _ = tokio::signal::ctrl_c() => {
            tracing::info!("Shutdown signal received");
            Ok(())
        }
    }
}
