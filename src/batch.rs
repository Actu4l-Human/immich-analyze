//! Batch mode: process all existing assets and print the final summary.

use crate::{
    args::Args,
    error::AnalysisError,
    immich_api::{ApiProvider, AssetRef},
    progress::Indicator,
    runner::{BatchEntry, Runner},
    utils::shutdown_signal,
};
use std::collections::HashSet;
use tokio::sync::oneshot;

/// Processes every existing asset in the Immich library and prints the final summary.
///
/// # Errors
/// Returns an error if discovery, submission, or processing any asset fails.
pub async fn run(
    args: &Args,
    immich_api_provider: &ApiProvider,
    runner: Runner,
    initial_batch: Option<oneshot::Receiver<Vec<AssetRef>>>,
) -> Result<(), Box<dyn std::error::Error>> {
    println!("{}", rust_i18n::t!("main.processing_existing_images"));

    let shutdown = shutdown_signal();
    tokio::pin!(shutdown);

    let discover = async {
        if let Some(receiver) = initial_batch {
            return receiver
                .await
                .map_err(|_| "Monitor stopped before initial sync".into());
        }
        let mut assets = immich_api_provider.get_assets().await?;
        let mut seen = HashSet::with_capacity(assets.len());
        assets.retain(|asset| seen.insert(asset.id));
        Ok::<_, Box<dyn std::error::Error>>(assets)
    };
    let assets = tokio::select! {
        biased;
        () = &mut shutdown => {
            println!("{}", rust_i18n::t!("main.batch_interrupted"));
            return Ok(());
        }
        assets = discover => assets?,
    };

    println!(
        "{}",
        rust_i18n::t!("main.images_to_process", count = assets.len().to_string())
    );

    let progress = Indicator::new(
        assets.len() as u64,
        &rust_i18n::t!("progress.processing_complete"),
    );

    let results = tokio::select! {
        results = runner.analyze_batch(assets, progress) => results?,
        () = &mut shutdown => {
            println!("{}", rust_i18n::t!("main.batch_interrupted"));
            return Ok(());
        }
    };

    let failed = report_batch(&results, !args.no_final_output, args.max_concurrent > 1);
    if failed > 0 {
        return Err(rust_i18n::t!("main.failed", count = failed.to_string())
            .to_string()
            .into());
    }
    println!("{}", rust_i18n::t!("main.asset_descriptions_updated"));
    Ok(())
}

fn report_batch(results: &[BatchEntry], show_results: bool, use_sorting: bool) -> u32 {
    let mut successful = 0_u32;
    let mut failed = 0_u32;
    let mut skipped = 0_u32;
    let mut blocked = 0_u32;
    let mut output_lines = Vec::new();
    for (asset_id, result) in results {
        let (counter, status) = match result {
            Ok(Ok(_)) => (&mut successful, "status.success"),
            Ok(Err(
                AnalysisError::AlreadyProcessed { .. } | AnalysisError::AssetNotFound { .. },
            )) => (&mut skipped, "status.skipped"),
            Ok(Err(AnalysisError::PermanentlyRejected { .. })) => (&mut blocked, "status.blocked"),
            Ok(Err(_)) | Err(_) => (&mut failed, "status.error"),
        };
        *counter = counter.saturating_add(1);
        if show_results {
            let message = match result {
                Ok(Ok(analysis)) => std::borrow::Cow::Borrowed(analysis.description.as_str()),
                Ok(Err(err)) => std::borrow::Cow::Owned(err.user_message()),
                Err(err) => std::borrow::Cow::Owned(err.user_message()),
            };
            output_lines.push(format!(
                "{} [{asset_id}] {message}\n{}",
                rust_i18n::t!(status),
                "-".repeat(80)
            ));
        }
    }
    if show_results {
        println!("{}", rust_i18n::t!("main.analysis_results"));
        println!("{}", "-".repeat(31));
        if use_sorting {
            output_lines.sort();
        }
        for line in output_lines {
            println!("{line}");
        }
        print_statistics(successful, failed, skipped, blocked);
    }
    failed
}

fn print_statistics(successful: u32, failed: u32, skipped: u32, blocked: u32) {
    #[expect(clippy::arithmetic_side_effects)]
    let total = u64::from(successful) + u64::from(failed) + u64::from(skipped) + u64::from(blocked);
    println!("{}", rust_i18n::t!("main.statistics"));
    println!(
        "{}",
        rust_i18n::t!("main.successful", count = successful.to_string())
    );
    println!(
        "{}",
        rust_i18n::t!("main.failed", count = failed.to_string())
    );
    if skipped > 0 {
        println!(
            "{}",
            rust_i18n::t!("main.skipped", count = skipped.to_string())
        );
    }
    if blocked > 0 {
        println!(
            "{}",
            rust_i18n::t!("main.blocked", count = blocked.to_string())
        );
        println!("{}", rust_i18n::t!("main.blocked_hint"));
    }
    println!(
        "{}",
        rust_i18n::t!("main.total_processed", count = total.to_string())
    );
    if failed > 0 {
        print_error_recommendations();
    }
}

fn print_error_recommendations() {
    println!("{}", rust_i18n::t!("main.error_recommendations"));
    println!("• {}", rust_i18n::t!("recommendation.check_service_status"));
    println!("• {}", rust_i18n::t!("recommendation.check_file_sizes"));
    println!("• {}", rust_i18n::t!("recommendation.reduce_concurrency"));
    println!("• {}", rust_i18n::t!("recommendation.use_monitor_mode"));
    println!("• {}", rust_i18n::t!("recommendation.check_ai_servers"));
}

#[cfg(test)]
mod tests {
    use super::{AnalysisError, report_batch};
    use crate::error::SubmitError;
    use uuid::Uuid;

    #[test]
    fn batch_failures_exclude_skips_and_do_not_depend_on_output() {
        let id = Uuid::nil();
        let mut results = vec![
            (
                id,
                Ok(Err(AnalysisError::AlreadyProcessed { asset_id: id })),
            ),
            (id, Ok(Err(AnalysisError::AssetNotFound { asset_id: id }))),
            (
                id,
                Ok(Err(AnalysisError::PermanentlyRejected {
                    asset_id: id,
                    reason: "blocked".to_owned(),
                })),
            ),
        ];
        assert_eq!(report_batch(&results, false, false), 0);
        results.push((id, Ok(Err(AnalysisError::AiRequestTimeout))));
        results.push((id, Err(SubmitError::WorkerStopped)));
        assert_eq!(report_batch(&results, false, false), 2);
        assert_eq!(report_batch(&results, true, true), 2);
    }
}
