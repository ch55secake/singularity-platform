//! Successful pass timestamps shared by the one-off workers and the API.
use std::{collections::BTreeMap, env, path::PathBuf};

fn marker(worker: &str) -> PathBuf {
    env::var_os("SINGULARITY_SPOOL_PATH")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(crate::DEFAULT_SPOOL))
        .with_file_name(format!(".last-{worker}-pass"))
}

pub(crate) async fn run(
    worker: &str,
    pass: impl Future<Output = Result<(), Box<dyn std::error::Error>>>,
) -> Result<(), Box<dyn std::error::Error>> {
    pass.await?;
    if let Err(error) = tokio::fs::write(marker(worker), crate::now_seconds().to_string()).await {
        tracing::warn!(worker, %error, "Could not save worker timestamp");
    }
    Ok(())
}

pub(crate) async fn last_passes() -> BTreeMap<String, u64> {
    let mut times = BTreeMap::new();
    for worker in ["metadata", "parser", "replay"] {
        if let Ok(text) = tokio::fs::read_to_string(marker(worker)).await
            && let Ok(time) = text.trim().parse()
        {
            times.insert(worker.to_string(), time);
        }
    }
    times
}
