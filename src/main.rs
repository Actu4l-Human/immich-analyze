#![warn(non_ascii_idents)]

use clap::Parser as _;
use std::{collections::HashSet, path::Path, process::ExitCode, sync::Arc};
use tokio::sync::oneshot;
use tokio_postgres::NoTls;

mod args;
mod config;
mod data_access;
mod database;
mod error;
mod file_processing;
mod health;
mod host_manager;
mod immich_api;
mod monitor;
mod progress;
mod prompt_enricher;
mod utils;
mod video_analysis;

use args::{Args, OverwritePolicy};
use config::{MonitorConfig, ProcessingContext};
use data_access::{DataAccess, DataAccessMode};
use file_processing::process_files_concurrently;
use immich_api::AssetRef;
use monitor::monitor_folder;
use progress::SimpleProgress;
use utils::{
    determine_locale, format_error_chain, get_system_locale, validate_args,
    validate_immich_directory,
};
use video_analysis::VideoAnalyzer;

rust_i18n::i18n!("locales", fallback = "en");

#[tokio::main]
async fn main() -> Result<ExitCode, Box<dyn std::error::Error>> {
    // Initialize logger to enable debug logging
    env_logger::init();

    let system_locale = get_system_locale();
    let available_locales = rust_i18n::available_locales!();
    let args = Args::parse();

    let final_locale = determine_locale(&args.lang, &system_locale, &available_locales);
    rust_i18n::set_locale(&final_locale);
    println!(
        "{}",
        rust_i18n::t!("autodetect.locale_selected", locale = final_locale)
    );

    validate_args(&args)?;
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(args.timeout))
        .build()?;
    let video_analyzer = VideoAnalyzer::from_args(&args, client.clone()).await?;

    // Start health check HTTP server for Docker HEALTHCHECK
    let health_port = args.health_port;
    tokio::spawn(async move {
        health::start_health_server(health_port).await;
    });

    // Create data access based on mode
    let data_access = match args.data_access_mode {
        DataAccessMode::Database => {
            let (pg_client, connection) =
                tokio_postgres::connect(&args.postgres_url, NoTls).await?;
            tokio::spawn(async move {
                if let Err(err) = connection.await {
                    eprintln!(
                        "{}",
                        rust_i18n::t!(
                            "error.postgres_connection_error",
                            error = format_error_chain(&err)
                        )
                    );
                }
            });
            let pg_client_arc = Arc::new(pg_client);
            println!("{}", rust_i18n::t!("main.postgres_connected"));
            if let Err(err) = database::check_database_connection(&pg_client_arc).await {
                eprintln!(
                    "{}",
                    rust_i18n::t!(
                        "error.database_connection_failed",
                        error = format_error_chain(&err)
                    )
                );
                std::process::exit(1);
            }
            let immich_root = Path::new(&args.immich_root);
            validate_immich_directory(immich_root)?;
            DataAccess::new_database(pg_client_arc, immich_root.to_path_buf())
        }
        DataAccessMode::ImmichApi => {
            let api_url = args.immich_api_url.as_ref().ok_or(
                "IMMICH_API_URL required for API mode. Set via --immich-api-url or IMMICH_API_URL env var"
            )?;
            if args.immich_api_keys.is_empty() {
                return Err("IMMICH_API_KEY required for API mode. Set via --immich-api-keys or IMMICH_API_KEY env var (comma-separated for multiple keys)".into());
            }
            let provider = immich_api::ImmichApiProvider::new(api_url, &args.immich_api_keys)?;
            if !args.no_wait_for_immich {
                let timeout_display = if args.wait_timeout == 0 {
                    "∞".to_owned()
                } else {
                    args.wait_timeout.to_string()
                };
                println!(
                    "{}",
                    rust_i18n::t!("main.waiting_for_immich", timeout = timeout_display)
                );
                provider
                    .wait_until_ready(args.wait_timeout, args.wait_retry_interval)
                    .await?;
                println!("{}", rust_i18n::t!("main.immich_ready"));
            }
            println!(
                "{}",
                rust_i18n::t!(
                    "main.immich_api_connected",
                    key_count = args.immich_api_keys.len().to_string()
                )
            );
            DataAccess::new_api(Arc::new(provider))
        }
    };

    let ctx = Arc::new(ProcessingContext::new(
        &args,
        data_access,
        client,
        video_analyzer,
    ));
    if args.combined {
        run_combined_mode(&args, &ctx, &final_locale).await?;
    } else if args.monitor {
        run_monitor_mode(&args, &ctx, &final_locale, None).await?;
    } else if let Err(error) = run_batch_mode(&args, &ctx, &final_locale, None).await {
        eprintln!("{}", format_error_chain(error.as_ref()));
        return Ok(ExitCode::FAILURE);
    }

    Ok(ExitCode::SUCCESS)
}

async fn run_combined_mode(
    args: &Args,
    ctx: &Arc<ProcessingContext>,
    locale: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    println!("{}", rust_i18n::t!("main.combined_mode_activated"));
    // In API mode the monitor's first successful scan is the batch. Two
    // independent scans can silently miss an upload between their snapshots.
    let (sender, receiver) = if matches!(ctx.data_access, DataAccess::ImmichApi { .. }) {
        let (tx, rx) = oneshot::channel();
        (Some(tx), Some(rx))
    } else {
        (None, None)
    };
    let batch = async {
        println!("{}", rust_i18n::t!("main.processing_existing_images"));
        match run_batch_mode(args, ctx, locale, receiver).await {
            Ok(()) => println!("{}", rust_i18n::t!("main.batch_mode_completed")),
            Err(err) => eprintln!(
                "{}",
                rust_i18n::t!(
                    "error.batch_mode_failed",
                    error = format_error_chain(err.as_ref())
                )
            ),
        }
    };
    println!(
        "{}",
        rust_i18n::t!("main.monitor_mode_started_in_background")
    );
    let monitor = run_monitor_mode(args, ctx, locale, sender);
    tokio::pin!(monitor);
    tokio::select! {
        result = &mut monitor => return result,
        () = batch => {}
    }
    monitor.await
}

async fn run_monitor_mode(
    args: &Args,
    ctx: &Arc<ProcessingContext>,
    locale: &str,
    initial_batch: Option<oneshot::Sender<Vec<AssetRef>>>,
) -> Result<(), Box<dyn std::error::Error>> {
    println!("{}", rust_i18n::t!("main.monitor_mode_activated"));
    let overwrite_policy = args.effective_overwrite_policy();
    match overwrite_policy {
        OverwritePolicy::All => println!("{}", rust_i18n::t!("main.ignore_existing_enabled")),
        OverwritePolicy::MissingAi => println!("{}", rust_i18n::t!("main.missing_ai_enabled")),
        OverwritePolicy::None => {}
    }
    let monitor_config = MonitorConfig::from_args(args, locale);
    monitor_folder(ctx, &monitor_config, initial_batch).await?;
    Ok(())
}

async fn run_batch_mode(
    args: &Args,
    ctx: &ProcessingContext,
    locale: &str,
    initial_batch: Option<oneshot::Receiver<Vec<AssetRef>>>,
) -> Result<(), Box<dyn std::error::Error>> {
    println!(
        "{}",
        rust_i18n::t!("main.database_connected", path = "Immich data source")
    );

    let assets = if let Some(receiver) = initial_batch {
        receiver.await?
    } else {
        let mut assets = ctx.data_access.get_assets_to_process().await?;
        let mut seen = HashSet::with_capacity(assets.len());
        assets.retain(|asset| seen.insert(asset.id));
        assets
    };

    println!(
        "{}",
        rust_i18n::t!("main.images_to_process", count = assets.len().to_string())
    );
    println!(
        "{}",
        rust_i18n::t!("main.model_name", name = args.model_name)
    );
    println!(
        "{}",
        rust_i18n::t!(
            "main.max_concurrent",
            count = args.max_concurrent.to_string()
        )
    );
    println!(
        "{}",
        rust_i18n::t!("main.timeout", seconds = args.timeout.to_string())
    );
    let overwrite_policy = args.effective_overwrite_policy();
    match overwrite_policy {
        OverwritePolicy::All => println!("{}", rust_i18n::t!("main.ignore_existing_enabled")),
        OverwritePolicy::MissingAi => println!("{}", rust_i18n::t!("main.missing_ai_enabled")),
        OverwritePolicy::None => {}
    }

    let total = assets.len() as u64;
    let progress = Arc::new(tokio::sync::Mutex::new(SimpleProgress::new(total)));

    let results =
        process_files_concurrently(assets, ctx, args.max_concurrent, locale, progress).await;

    let failed =
        file_processing::report_batch(&results, !args.no_final_output, args.max_concurrent > 1);
    if failed > 0 {
        return Err(rust_i18n::t!("main.failed", count = failed.to_string())
            .to_string()
            .into());
    }
    Ok(())
}
