use crate::{
    config::ProcessingContext,
    database::ImageAnalysisResult,
    error::ImageAnalysisError,
    health::mark_activity,
    immich_api::AssetRef,
    progress::SimpleProgress,
    prompt_enricher::{enrich_prompt, enrich_prompt_if_needed},
    utils::{
        OverwriteDecision, build_final_description, check_overwrite_policy, is_preview_filename,
    },
    video_analysis::VideoAnalyzer,
};
use futures::stream::{self, StreamExt as _};
use log::{error, warn};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
};
use tokio::sync::Mutex;
use uuid::Uuid;

/// Get all preview image files from Immich thumbs directory.
///
/// This function is used in database mode to scan the filesystem for preview files.
pub async fn get_immich_preview_files(
    immich_root: &Path,
) -> Result<Vec<PathBuf>, ImageAnalysisError> {
    let thumbs_dir = immich_root.join("thumbs");
    if !thumbs_dir.exists() {
        return Err(ImageAnalysisError::InvalidImmichStructure {
            error: rust_i18n::t!(
                "error.thumbs_directory_not_found",
                path = thumbs_dir.display().to_string()
            )
            .to_string(),
        });
    }
    if !thumbs_dir.is_dir() {
        return Err(ImageAnalysisError::InvalidImmichStructure {
            error: rust_i18n::t!(
                "error.thumbs_path_not_directory",
                path = thumbs_dir.display().to_string()
            )
            .to_string(),
        });
    }
    let mut preview_files = Vec::new();
    let mut stack = vec![thumbs_dir];
    while let Some(current_dir) = stack.pop() {
        match tokio::fs::read_dir(&current_dir).await {
            Ok(mut entries) => {
                while let Ok(Some(entry)) = entries.next_entry().await {
                    let path = entry.path();
                    if path.is_dir() {
                        stack.push(path);
                    } else if path.is_file()
                        && let Some(filename) = path.file_name().and_then(|name| name.to_str())
                        && is_preview_filename(filename)
                    {
                        preview_files.push(path);
                    }
                }
            }
            Err(err) => {
                error!("Error reading directory {}: {}", current_dir.display(), err);
            }
        }
    }
    Ok(preview_files)
}

async fn load_preview(
    ctx: &ProcessingContext,
    asset_id: Uuid,
) -> Result<String, ImageAnalysisError> {
    // Retry the read, not the entire pipeline: a write failure must never
    // cause a second model request or replay an ambiguous description update.
    let mut attempt = 1_u32;
    loop {
        match ctx.data_access.preview_base64(&asset_id).await {
            Err(err)
                if err.is_retryable()
                    && ctx.max_retries.is_none_or(|limit| attempt < limit.get()) =>
            {
                warn!("Retrying preview download for {asset_id} after attempt {attempt}");
                tokio::time::sleep(ctx.retry_delay).await;
                attempt = attempt.saturating_add(1);
            }
            result => return result,
        }
    }
}

pub async fn process_asset(
    ctx: &ProcessingContext,
    asset_id: Uuid,
) -> Result<ImageAnalysisResult, ImageAnalysisError> {
    let _slot = ctx.slots.acquire().await.expect("worker pool stays open");
    let data_access = &ctx.data_access;
    let existing_description =
        match check_overwrite_policy(data_access, &asset_id, ctx.overwrite_policy).await? {
            OverwriteDecision::Skip => {
                return Err(ImageAnalysisError::AlreadyProcessed {
                    filename: asset_id.to_string(),
                });
            }
            OverwriteDecision::AnalyzeFresh => None,
            OverwriteDecision::PreserveExisting(description) => Some(description),
        };
    let (video_analyzer, asset_metadata) = if let Some(analyzer) = &ctx.video_analyzer {
        let metadata = data_access.get_asset_metadata(&asset_id).await?;
        let selected = match metadata.r#type.as_deref() {
            Some("VIDEO") => Some(analyzer),
            Some("IMAGE") => None,
            _ => {
                return Err(ImageAnalysisError::ProcessingError {
                    filename: asset_id.to_string(),
                    error: "Asset type is missing or unsupported for media analysis".to_owned(),
                });
            }
        };
        (selected, Some(metadata))
    } else {
        (None, None)
    };
    let base_prompt = video_analyzer.map_or(ctx.prompt.as_str(), VideoAnalyzer::prompt);
    let final_prompt = if ctx.enrich_prompt {
        match asset_metadata {
            Some(metadata) => enrich_prompt(base_prompt, metadata),
            None => enrich_prompt_if_needed(ctx, &asset_id)
                .await
                .unwrap_or_else(|| base_prompt.to_owned()),
        }
    } else {
        base_prompt.to_owned()
    };
    let analysis = if let Some(analyzer) = video_analyzer {
        analyzer
            .analyze(data_access, asset_id, &final_prompt)
            .await?
    } else {
        let preview = load_preview(ctx, asset_id).await?;
        ctx.host_manager
            .analyze_image(asset_id, preview, &final_prompt)
            .await?
    };
    let final_description = build_final_description(
        &analysis,
        data_access,
        ctx.preserve_human,
        existing_description,
        ctx.disable_ai_wrapper,
    )
    .await?;
    data_access
        .update_description(&asset_id, &final_description)
        .await?;
    Ok(analysis)
}

const fn is_skipped(error: &ImageAnalysisError) -> bool {
    matches!(
        error,
        ImageAnalysisError::AlreadyProcessed { .. }
            | ImageAnalysisError::InvalidUuid { .. }
            | ImageAnalysisError::AssetNotFound { .. }
    )
}

pub async fn process_files_concurrently(
    assets: Vec<AssetRef>,
    ctx: &ProcessingContext,
    max_concurrent: usize,
    locale: &str,
    progress: Arc<Mutex<SimpleProgress>>,
) -> Vec<(String, Result<ImageAnalysisResult, ImageAnalysisError>)> {
    stream::iter(assets.into_iter().map(|asset| {
        let progress_clone = Arc::clone(&progress);
        let asset_id = asset.id;
        async move {
            rust_i18n::set_locale(locale);
            mark_activity();
            let filename = asset_id.to_string();
            progress_clone
                .lock()
                .await
                .set_message(&rust_i18n::t!("progress.processing", filename = filename));

            let result = process_asset(ctx, asset_id).await;
            let mut display = progress_clone.lock().await;
            match &result {
                Ok(_) => display
                    .set_message_and_inc(&rust_i18n::t!("progress.finished", filename = filename)),
                Err(error) if is_skipped(error) => display.set_message_and_dec_total(
                    &rust_i18n::t!("progress.skipped", filename = filename),
                ),
                Err(_) => display
                    .set_message_and_inc(&rust_i18n::t!("progress.error", filename = filename)),
            }
            (filename, result)
        }
    }))
    .buffer_unordered(max_concurrent)
    .collect::<Vec<_>>()
    .await
}

/// Return the number of failed assets even when the final report is disabled.
#[must_use]
pub fn report_batch(
    results: &[(String, Result<ImageAnalysisResult, ImageAnalysisError>)],
    show_results: bool,
    use_sorting: bool,
) -> u32 {
    let mut successful = 0_u32;
    let mut failed = 0_u32;
    let mut skipped = 0_u32;
    let mut output_lines = Vec::new();
    for (filename, result) in results {
        let status = match result {
            Ok(_) => {
                successful = successful.saturating_add(1);
                "status.success"
            }
            Err(error) if is_skipped(error) => {
                skipped = skipped.saturating_add(1);
                "status.skipped"
            }
            Err(_) => {
                failed = failed.saturating_add(1);
                "status.error"
            }
        };
        if show_results {
            let message = match result {
                Ok(analysis) => std::borrow::Cow::Borrowed(analysis.description.as_str()),
                Err(ImageAnalysisError::InvalidUuid { filename }) => {
                    rust_i18n::t!("error.invalid_uuid_filename", filename = filename)
                }
                Err(ImageAnalysisError::InvalidImmichStructure { error }) => {
                    rust_i18n::t!("error.invalid_immich_structure", error = error)
                }
                Err(error) => std::borrow::Cow::Owned(error.user_message()),
            };
            output_lines.push(format!(
                "{} [{filename}] {message}\n{}",
                rust_i18n::t!(status),
                "-".repeat(80)
            ));
        }
    }

    if failed == 0 {
        println!("{}", rust_i18n::t!("progress.processing_complete"));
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
        print_statistics(successful, failed, skipped);
    }
    failed
}

fn print_statistics(successful: u32, failed: u32, skipped: u32) {
    #[expect(clippy::arithmetic_side_effects)]
    let total = u64::from(successful) + u64::from(failed) + u64::from(skipped);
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
    println!(
        "{}",
        rust_i18n::t!("main.total_processed", count = total.to_string())
    );
    if failed > 0 {
        print_error_recommendations();
    } else {
        println!("{}", rust_i18n::t!("main.database_updates_complete"));
    }
}

fn print_error_recommendations() {
    println!("{}", rust_i18n::t!("main.error_recommendations"));
    println!("• {}", rust_i18n::t!("recommendation.check_service_status"));
    println!("• {}", rust_i18n::t!("recommendation.check_file_sizes"));
    println!("• {}", rust_i18n::t!("recommendation.reduce_concurrency"));
    println!("• {}", rust_i18n::t!("recommendation.use_monitor_mode"));
    println!(
        "• {}",
        rust_i18n::t!("recommendation.check_database_connection")
    );
    println!(
        "• {}",
        rust_i18n::t!("recommendation.check_immich_structure")
    );
    println!("• {}", rust_i18n::t!("recommendation.check_ai_servers"));
}

#[cfg(test)]
mod tests {
    use super::{ImageAnalysisError, ImageAnalysisResult, Uuid, report_batch};

    #[test]
    fn batch_failures_exclude_skips_and_do_not_depend_on_output() {
        let mut results = vec![
            (
                "processed".to_owned(),
                Ok(ImageAnalysisResult {
                    asset_id: Uuid::nil(),
                    description: "example".to_owned(),
                }),
            ),
            (
                "existing".to_owned(),
                Err(ImageAnalysisError::AlreadyProcessed {
                    filename: "existing".to_owned(),
                }),
            ),
            (
                "invalid".to_owned(),
                Err(ImageAnalysisError::InvalidUuid {
                    filename: "invalid".to_owned(),
                }),
            ),
            (
                "missing".to_owned(),
                Err(ImageAnalysisError::AssetNotFound {
                    asset_id: Uuid::nil(),
                }),
            ),
        ];
        assert_eq!(report_batch(&results, false, false), 0);
        results.push((
            "timeout".to_owned(),
            Err(ImageAnalysisError::AiRequestTimeout),
        ));
        results.push((
            "empty".to_owned(),
            Err(ImageAnalysisError::EmptyFile {
                filename: "empty".to_owned(),
            }),
        ));
        assert_eq!(report_batch(&results, false, false), 2);
        assert_eq!(report_batch(&results, true, true), 2);
    }
}
