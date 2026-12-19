use crate::{
    config::{MonitorConfig, ProcessingContext},
    data_access::DataAccess,
    error::ImageAnalysisError,
    file_processing::process_asset,
    health::mark_activity,
    immich_api::{AssetRef, ImmichApiProvider},
    utils::{extract_uuid_from_preview_filename, filename_from_path, is_preview_filename},
};
use chrono::{DateTime, Utc};
use log::error;
use notify::{
    event::ModifyKind,
    {Config, EventKind, RecommendedWatcher, RecursiveMode, Watcher as _},
};
use std::{
    collections::{HashMap, HashSet},
    path::Path,
    sync::{
        Arc, Mutex,
        mpsc::{self, Receiver, Sender},
    },
    time::{Duration, Instant},
};
use tokio::{
    signal::unix::{SignalKind, signal},
    sync::{mpsc as tokio_mpsc, oneshot},
    time::MissedTickBehavior,
};
use uuid::Uuid;

/// Process new file with stability checking using `data_access` abstraction.
pub async fn process_new_file(
    ctx: &ProcessingContext,
    preview_path: &Path,
    file_write_timeout: u64,
    file_check_interval: u64,
) -> Result<(), ImageAnalysisError> {
    let filename = filename_from_path(preview_path);
    println!(
        "{}",
        rust_i18n::t!("monitor.file_detected", filename = filename)
    );
    let start_time = Instant::now();
    let mut last_size = 0;
    let mut stable_count = 0_u8;
    let timeout_duration = Duration::from_secs(file_write_timeout);
    let check_interval = Duration::from_millis(file_check_interval);
    // Wait for file to be stable
    while start_time.elapsed() < timeout_duration {
        if let Ok(metadata) = tokio::fs::metadata(preview_path).await {
            let current_size = metadata.len();
            if current_size == last_size && current_size > 0 {
                stable_count = stable_count.saturating_add(1);
                if stable_count >= 3 {
                    break;
                }
            } else {
                stable_count = 0;
                last_size = current_size;
            }
        }
        tokio::time::sleep(check_interval).await;
    }
    if start_time.elapsed() >= timeout_duration {
        return Err(ImageAnalysisError::FileWriteTimeout {
            timeout: file_write_timeout,
            filename: filename.clone(),
        });
    }
    println!(
        "{}",
        rust_i18n::t!("monitor.file_stable", filename = filename)
    );
    let asset_id = extract_uuid_from_preview_filename(&filename)?;

    match process_asset(ctx, asset_id).await {
        Ok(_) => {
            println!(
                "{}",
                rust_i18n::t!("monitor.processing_success", filename = filename)
            );
            println!(
                "{}",
                rust_i18n::t!("monitor.database_updated", filename = filename)
            );
            Ok(())
        }
        Err(ImageAnalysisError::AlreadyProcessed { .. }) => {
            println!(
                "{}",
                rust_i18n::t!("monitor.file_already_in_db", filename = filename)
            );
            Ok(())
        }
        Err(err) => Err(err),
    }
}

/// Monitor for new files using `data_access` abstraction.
///
/// # Database mode
/// Uses filesystem watcher on thumbs/ directory.
///
/// # `ImmichApi` mode
/// Uses polling via `get_assets_to_process()` to detect new assets.
pub async fn monitor_folder(
    ctx: &Arc<ProcessingContext>,
    config: &MonitorConfig,
    initial_batch: Option<oneshot::Sender<Vec<AssetRef>>>,
) -> Result<(), Box<dyn std::error::Error>> {
    rust_i18n::set_locale(&config.lang);

    let (stop_tx, mut stop_rx) = tokio_mpsc::channel(1);
    // Handle CTRL-C signal
    tokio::spawn({
        let lang_clone = config.lang.clone();
        async move {
            rust_i18n::set_locale(&lang_clone);
            let mut sigterm =
                signal(SignalKind::terminate()).expect("Failed to set up SIGTERM handler");
            let mut sigint =
                signal(SignalKind::interrupt()).expect("Failed to set up SIGINT handler");
            tokio::select! {
                _ = sigterm.recv() => {
                    println!("{}", rust_i18n::t!("monitor.stop_signal_received", signal = "SIGTERM"));
                }
                _ = sigint.recv() => {
                    println!("{}", rust_i18n::t!("monitor.stop_signal_received", signal = "SIGINT"));
                }
            }
            let _: Result<(), tokio_mpsc::error::SendError<()>> = stop_tx.send(()).await;
        }
    });

    match &ctx.data_access {
        // ========== DATABASE MODE: filesystem monitoring ==========
        DataAccess::Database { immich_root, .. } => {
            let thumbs_dir = immich_root.join("thumbs");
            if !thumbs_dir.exists() {
                return Err(Box::new(ImageAnalysisError::InvalidImmichStructure {
                    error: rust_i18n::t!(
                        "error.thumbs_directory_not_found",
                        path = thumbs_dir.display().to_string()
                    )
                    .to_string(),
                }));
            }

            println!(
                "{}",
                rust_i18n::t!(
                    "monitor.folder_monitoring_started",
                    path = thumbs_dir.display().to_string()
                )
            );
            println!("{}", rust_i18n::t!("monitor.stop_instructions"));

            let (event_tx, event_rx): (
                Sender<notify::Result<notify::Event>>,
                Receiver<notify::Result<notify::Event>>,
            ) = mpsc::channel();

            let mut watcher = RecommendedWatcher::new(event_tx, Config::default())?;
            watcher.watch(&thumbs_dir, RecursiveMode::Recursive)?;

            let processing_files = Arc::new(Mutex::new(HashSet::<String>::new()));
            let mut last_events: HashMap<String, Instant> = HashMap::new();
            let mut interval = tokio::time::interval(Duration::from_millis(100));
            interval.set_missed_tick_behavior(MissedTickBehavior::Skip);

            loop {
                tokio::select! {
                    Some(()) = stop_rx.recv() => {
                        println!("{}", rust_i18n::t!("monitor.stopping_monitoring"));
                        drop(watcher);
                        return Ok(());
                    }
                    _ = interval.tick() => {
                        mark_activity();
                        handle_fs_events(
                            &event_rx,
                            &mut last_events,
                            &processing_files,
                            config,
                            ctx,
                        );
                    }
                }
            }
        }

        // ========== IMMICH API MODE: polling-based monitoring ==========
        DataAccess::ImmichApi { provider } => {
            println!("{}", rust_i18n::t!("monitor.api_monitoring_started"));
            println!("{}", rust_i18n::t!("monitor.stop_instructions"));

            let mut state = ApiPollState {
                initial_batch,
                ..ApiPollState::default()
            };
            let mut poll_interval =
                tokio::time::interval(Duration::from_secs(u64::from(config.api_poll_interval)));
            poll_interval.set_missed_tick_behavior(MissedTickBehavior::Skip);

            loop {
                tokio::select! {
                    Some(()) = stop_rx.recv() => {
                        println!("{}", rust_i18n::t!("monitor.stopping_monitoring"));
                        return Ok(());
                    }
                    _ = poll_interval.tick() => {
                        mark_activity();
                        handle_api_poll(provider, &mut state, config, ctx).await;
                    }
                }
            }
        }
    }
}

fn handle_fs_events(
    event_rx: &Receiver<notify::Result<notify::Event>>,
    last_events: &mut HashMap<String, Instant>,
    processing_files: &Arc<Mutex<HashSet<String>>>,
    config: &MonitorConfig,
    ctx: &Arc<ProcessingContext>,
) {
    while let Ok(event) = event_rx.try_recv() {
        match event {
            Ok(event_val) => {
                if let EventKind::Create(_) | EventKind::Modify(ModifyKind::Data(_)) =
                    event_val.kind
                    && let Some(path_buf) = event_val.paths.first()
                {
                    let path = path_buf.as_path();
                    if path.is_file()
                        && let Some(filename_str) = path.file_name().and_then(|n| n.to_str())
                    {
                        let filename = filename_str.to_owned();
                        if !is_preview_filename(&filename) {
                            continue;
                        }

                        let now = Instant::now();
                        let cooldown_duration = Duration::from_secs(config.event_cooldown);
                        if let Some(last_time) = last_events.get(&filename)
                            && now.duration_since(*last_time) < cooldown_duration
                        {
                            println!(
                                "{}",
                                rust_i18n::t!(
                                    "monitor.skipping_duplicate_event",
                                    filename = filename,
                                    cooldown = config.event_cooldown.to_string()
                                )
                            );
                            continue;
                        }
                        last_events.insert(filename.clone(), now);

                        {
                            let files = processing_files
                                .lock()
                                .expect("Failed to lock processing files");
                            if files.contains(&filename) {
                                println!(
                                    "{}",
                                    rust_i18n::t!(
                                        "monitor.file_already_processing",
                                        filename = filename
                                    )
                                );
                                continue;
                            }
                        }

                        println!(
                            "{}",
                            rust_i18n::t!("monitor.file_queued", filename = filename)
                        );
                        {
                            let mut files = processing_files
                                .lock()
                                .expect("Failed to lock processing files");
                            files.insert(filename.clone());
                        }

                        let worker = Arc::clone(ctx);
                        let path_clone = path.to_path_buf();
                        let processing_files_clone = Arc::clone(processing_files);
                        let config_clone = config.clone();

                        tokio::spawn(async move {
                            rust_i18n::set_locale(&config_clone.lang);
                            let result = process_new_file(
                                &worker,
                                &path_clone,
                                config_clone.file_write_timeout,
                                config_clone.file_check_interval,
                            )
                            .await;
                            {
                                let mut files = processing_files_clone
                                    .lock()
                                    .expect("Failed to lock processing files");
                                files.remove(&filename);
                            }
                            if let Err(err) = result {
                                match err {
                                    ImageAnalysisError::AlreadyProcessed { .. }
                                    | ImageAnalysisError::AssetNotFound { .. } => {}
                                    err => error!(
                                        "Background processing error for: {filename}: {}",
                                        err.user_message()
                                    ),
                                }
                            }
                        });
                    }
                }
            }
            Err(err) => {
                error!("Filesystem monitoring error: {err}");
            }
        }
    }
}

#[derive(Default)]
struct ApiPollState {
    known: HashSet<Uuid>,
    last_start: Option<DateTime<Utc>>,
    initial_batch: Option<oneshot::Sender<Vec<AssetRef>>>,
}

impl ApiPollState {
    fn since(&self, interval: u32) -> Option<String> {
        let overlap = chrono::Duration::seconds(i64::from(interval).saturating_mul(2));
        let since = self.last_start?.checked_sub_signed(overlap)?;
        Some(since.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string())
    }

    fn accept(&mut self, started: DateTime<Utc>, mut assets: Vec<AssetRef>) -> Vec<AssetRef> {
        // Overlapping polling windows and multiple API keys can return the same
        // asset. Reserve each ID once, before handing it to either queue.
        assets.retain(|asset| self.known.insert(asset.id));
        if self.last_start.replace(started).is_some() {
            return assets;
        }
        log::info!("Initial sync complete: {} assets indexed", assets.len());
        if let Some(batch) = self.initial_batch.take() {
            let _: Result<(), Vec<AssetRef>> = batch.send(assets);
        }
        Vec::new()
    }
}

async fn handle_api_poll(
    provider: &ImmichApiProvider,
    state: &mut ApiPollState,
    config: &MonitorConfig,
    ctx: &Arc<ProcessingContext>,
) {
    // The scan can span several pages or users. Anchor the next window at
    // its start so uploads during a long scan remain visible on the next poll.
    let started = Utc::now();
    let result = match state.since(config.api_poll_interval) {
        Some(since) => provider.get_assets_since_timestamp(since).await,
        None => provider.get_assets().await,
    };
    let assets = match result {
        Ok(assets) => state.accept(started, assets),
        Err(err) => {
            error!("API polling failed: {err}");
            return;
        }
    };

    for asset in assets {
        let asset_id = asset.id;
        println!(
            "{}",
            rust_i18n::t!("monitor.api_asset_queued", asset_id = asset_id.to_string())
        );
        let worker = Arc::clone(ctx);
        let lang = config.lang.clone();
        tokio::spawn(async move {
            rust_i18n::set_locale(&lang);
            match process_asset(&worker, asset_id).await {
                Ok(_)
                | Err(
                    ImageAnalysisError::AlreadyProcessed { .. }
                    | ImageAnalysisError::AssetNotFound { .. },
                ) => {}
                Err(err) => error!(
                    "Background processing error for: {asset_id}: {}",
                    err.user_message()
                ),
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::{ApiPollState, AssetRef, DateTime, Utc, Uuid, oneshot};

    fn asset(value: u128) -> AssetRef {
        AssetRef {
            id: Uuid::from_u128(value),
        }
    }

    #[test]
    fn combined_scan_owns_the_initial_batch_and_deduplicates_later_pages() {
        let (sender, mut receiver) = oneshot::channel();
        let mut state = ApiPollState {
            initial_batch: Some(sender),
            ..ApiPollState::default()
        };
        let first = DateTime::<Utc>::from_timestamp(60, 0).expect("start");
        assert!(state.accept(first, vec![asset(1), asset(1)]).is_empty());
        let batch = receiver.try_recv().expect("initial batch");
        assert_eq!(batch.len(), 1);
        assert_eq!(batch.first().expect("batch asset").id, asset(1).id);
        assert_eq!(state.since(5).as_deref(), Some("1970-01-01T00:00:50.000Z"));

        let next = DateTime::<Utc>::from_timestamp(120, 0).expect("start");
        let new = state.accept(next, vec![asset(1), asset(2), asset(2)]);
        assert_eq!(new.len(), 1);
        assert_eq!(new.first().expect("new asset").id, asset(2).id);
        assert_eq!(state.since(5).as_deref(), Some("1970-01-01T00:01:50.000Z"));
        assert!(state.accept(next, vec![asset(2)]).is_empty());
    }

    #[test]
    fn an_empty_initial_scan_does_not_swallow_the_first_upload() {
        let mut state = ApiPollState::default();
        let start = DateTime::<Utc>::UNIX_EPOCH;
        assert!(state.accept(start, Vec::new()).is_empty());
        assert_eq!(state.accept(start, vec![asset(1)]).len(), 1);
        assert!(state.accept(start, vec![asset(1)]).is_empty());
    }
}
