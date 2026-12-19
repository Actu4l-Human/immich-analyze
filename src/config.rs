use crate::{
    args::{Args, OverwritePolicy},
    data_access::DataAccess,
    host_manager::HostManager,
    video_analysis::VideoAnalyzer,
};
use reqwest::Client;
use std::{num::NonZeroU32, time::Duration};
use tokio::sync::Semaphore;

#[derive(Debug, Clone)]
pub struct MonitorConfig {
    pub file_write_timeout: u64,
    pub file_check_interval: u64,
    pub event_cooldown: u64,
    pub lang: String,
    pub api_poll_interval: u32,
}

impl MonitorConfig {
    #[must_use]
    pub fn from_args(args: &Args, lang: &str) -> Self {
        Self {
            file_write_timeout: args.file_write_timeout,
            file_check_interval: args.file_check_interval,
            event_cooldown: args.event_cooldown,
            lang: lang.to_owned(),
            api_poll_interval: args.api_poll_interval,
        }
    }
}

/// Shared by the initial batch and both kinds of monitor. Independent queues
/// must not each have the full request budget in combined mode.
pub struct ProcessingContext {
    pub data_access: DataAccess,
    pub prompt: String,
    pub host_manager: HostManager,
    pub overwrite_policy: OverwritePolicy,
    pub enrich_prompt: bool,
    pub preserve_human: bool,
    pub disable_ai_wrapper: bool,
    pub video_analyzer: Option<VideoAnalyzer>,
    pub slots: Semaphore,
    pub max_retries: Option<NonZeroU32>,
    pub retry_delay: Duration,
}

impl ProcessingContext {
    pub fn new(
        args: &Args,
        data_access: DataAccess,
        client: Client,
        video_analyzer: Option<VideoAnalyzer>,
    ) -> Self {
        let max_retries = NonZeroU32::new(args.max_retries);
        let retry_delay = Duration::from_secs(args.retry_delay_seconds);
        Self {
            data_access,
            prompt: args.prompt.clone(),
            host_manager: HostManager::new(
                args.hosts.clone(),
                args.interface,
                client,
                args.model_name.clone(),
                args.timeout,
                max_retries,
                retry_delay,
                Duration::from_secs(args.unavailable_duration),
                args.api_key.clone(),
            ),
            overwrite_policy: args.effective_overwrite_policy(),
            enrich_prompt: args.enrich_prompt,
            preserve_human: args.preserve_human,
            disable_ai_wrapper: args.disable_ai_wrapper,
            video_analyzer,
            slots: Semaphore::new(args.max_concurrent),
            max_retries,
            retry_delay,
        }
    }
}
