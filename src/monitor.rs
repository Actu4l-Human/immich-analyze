use crate::{
    error::AnalysisError,
    health::mark_activity,
    immich_api::{ApiProvider, AssetRef},
    runner::Runner,
};
use chrono::{DateTime, Utc};
use log::error;
use std::{collections::HashSet, time::Duration};
use tokio::{
    signal::unix::{SignalKind, signal},
    sync::{mpsc as tokio_mpsc, oneshot},
    time::MissedTickBehavior,
};
use uuid::Uuid;

/// Monitor for new assets by polling the Immich API until a stop signal arrives.
///
/// # Panics
/// Panics if the poll interval is zero.
pub async fn run(
    immich_api_provider: &ApiProvider,
    api_poll_interval: u32,
    runner: Runner,
    initial_batch: Option<oneshot::Sender<Vec<AssetRef>>>,
) {
    let (stop_tx, mut stop_rx) = tokio_mpsc::channel(1);
    // Handle CTRL-C signal
    tokio::spawn(async move {
        let mut sigterm =
            signal(SignalKind::terminate()).expect("Failed to set up SIGTERM handler");
        let mut sigint = signal(SignalKind::interrupt()).expect("Failed to set up SIGINT handler");
        tokio::select! {
            _ = sigterm.recv() => {
                println!("{}", rust_i18n::t!("monitor.stop_signal_received", signal = "SIGTERM"));
            }
            _ = sigint.recv() => {
                println!("{}", rust_i18n::t!("monitor.stop_signal_received", signal = "SIGINT"));
            }
        }
        let _: Result<(), tokio_mpsc::error::SendError<()>> = stop_tx.send(()).await;
    });

    println!("{}", rust_i18n::t!("monitor.api_monitoring_started"));
    println!("{}", rust_i18n::t!("monitor.stop_instructions"));
    let mut state = ApiPollState {
        initial_batch,
        ..ApiPollState::default()
    };
    let mut poll_interval =
        tokio::time::interval(Duration::from_secs(u64::from(api_poll_interval)));
    poll_interval.set_missed_tick_behavior(MissedTickBehavior::Skip);

    loop {
        tokio::select! {
            Some(()) = stop_rx.recv() => {
                println!("{}", rust_i18n::t!("monitor.stopping_monitoring"));
                return;
            }
            _ = poll_interval.tick() => {
                mark_activity();
                handle_api_poll(immich_api_provider, &mut state, api_poll_interval, &runner).await;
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
        // Reserve each ID once across overlapping polling windows and API keys.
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
    provider: &ApiProvider,
    state: &mut ApiPollState,
    interval: u32,
    runner: &Runner,
) {
    // Anchor at scan start so uploads during a long paginated scan are not lost.
    let started = Utc::now();
    let result = match state.since(interval) {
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
        println!(
            "{}",
            rust_i18n::t!("monitor.api_asset_queued", asset_id = asset.id.to_string())
        );
        let worker = runner.clone();
        let asset_id = asset.id;

        tokio::spawn(async move {
            println!(
                "{}",
                rust_i18n::t!("monitor.asset_detected", asset_id = asset_id)
            );

            let analysis = match worker.analyze(asset_id).await {
                Ok(pipeline_result) => pipeline_result,
                Err(err) => {
                    error!(
                        "Failed to submit asset {asset_id} to the worker: {}",
                        err.user_message()
                    );
                    return;
                }
            };

            match analysis {
                Ok(_) => {
                    println!(
                        "{}",
                        rust_i18n::t!("monitor.processing_success", asset_id = asset_id)
                    );
                    println!(
                        "{}",
                        rust_i18n::t!("monitor.description_updated", asset_id = asset_id)
                    );
                }
                Err(AnalysisError::AlreadyProcessed { .. }) => {
                    println!(
                        "{}",
                        rust_i18n::t!("monitor.asset_already_described", asset_id = asset_id)
                    );
                }
                Err(AnalysisError::PermanentlyRejected { reason, .. }) => {
                    println!(
                        "{}",
                        rust_i18n::t!(
                            "error.permanently_rejected",
                            asset_id = asset_id,
                            reason = reason
                        )
                    );
                }
                Err(err) => {
                    if err.is_silent_background_error() {
                        eprintln!("{}", err.user_message());
                    } else {
                        error!(
                            "Background processing error for: {asset_id}: {}",
                            err.user_message()
                        );
                    }
                }
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::{ApiPollState, AssetRef, DateTime, Utc, Uuid, oneshot};

    const fn asset(value: u128) -> AssetRef {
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
