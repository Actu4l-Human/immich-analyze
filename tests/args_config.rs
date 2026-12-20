use clap::Parser as _;
use immich_analyze::{
    args::{Args, Interface, OverwritePolicy, ThumbnailSize},
    utils::validate_args,
};

fn parse(extra: &[&str]) -> Args {
    try_parse(extra).expect("arguments parse successfully")
}

fn try_parse(extra: &[&str]) -> Result<Args, clap::Error> {
    let mut argv = vec!["immich-analyze"];
    argv.extend_from_slice(extra);
    Args::try_parse_from(argv)
}

#[test]
fn explicit_values_override_defaults() {
    let args = parse(&[
        "--monitor",
        "--overwrite-existing",
        "--preserve-human",
        "--enrich-prompt",
        "--interface",
        "llamacpp",
        "--thumbnail-size",
        "thumbnail",
        "--api-poll-interval",
        "42",
        "--max-concurrent",
        "8",
        "--queue-capacity",
        "25",
        "--max-image-size",
        "1024",
        "--max-retries",
        "3",
        "--model-name",
        "custom-model",
        "--lang",
        "ru",
    ]);

    assert!(args.monitor);
    assert!(args.overwrite_existing);
    assert!(args.preserve_human);
    assert!(args.enrich_prompt);
    assert_eq!(args.interface, Interface::Llamacpp);
    assert_eq!(args.thumbnail_size, ThumbnailSize::Thumbnail);
    assert_eq!(args.api_poll_interval, 42);
    assert_eq!(args.max_concurrent, 8);
    assert_eq!(args.queue_capacity, 25);
    assert_eq!(args.max_image_size, 1024);
    assert_eq!(args.max_retries, 3);
    assert_eq!(args.model_name, "custom-model");
    assert_eq!(args.lang, "ru");
}

#[test]
fn overwrite_policy_takes_precedence_over_the_legacy_flag() {
    assert_eq!(
        parse(&["--overwrite-existing"]).effective_overwrite_policy(),
        OverwritePolicy::All
    );
    assert_eq!(
        parse(&["-O", "missing-ai"]).effective_overwrite_policy(),
        OverwritePolicy::MissingAi
    );
    assert_eq!(
        parse(&["-O", "none", "--overwrite-existing"]).effective_overwrite_policy(),
        OverwritePolicy::None
    );
}

#[test]
fn skip_processed_takes_precedence_over_overwrite_settings() {
    let overwrite_options: [&[&str]; 3] = [
        &["--overwrite-existing"],
        &["--overwrite-policy", "all"],
        &["--overwrite-policy", "missing-ai"],
    ];
    for overwrite_args in overwrite_options {
        let mut options = vec!["--skip-processed"];
        options.extend_from_slice(overwrite_args);
        assert_eq!(
            parse(&options).effective_overwrite_policy(),
            OverwritePolicy::None
        );
    }
}

#[test]
fn comma_separated_values_are_split() {
    let args = parse(&["--hosts", "http://a.example.com,http://b.example.com"]);

    assert_eq!(args.hosts, ["http://a.example.com", "http://b.example.com"]);

    let keys = parse(&["--immich-api-keys", "key-one,key-two"]).immich_api_keys;
    assert!(keys.contains(&"key-one".to_owned()));
    assert!(keys.contains(&"key-two".to_owned()));
}

#[test]
fn openrouter_defaults_to_their_own_host() {
    let args = parse(&["--interface", "openrouter"]);

    assert_eq!(args.interface, Interface::OpenRouter);
    assert_eq!(args.hosts, ["https://openrouter.ai/api"]);
}

#[test]
fn mutually_exclusive_flags_are_rejected() {
    assert!(try_parse(&["--preserve-human", "--disable-ai-wrapper"]).is_err());
}

#[test]
fn mode_flags_are_independent_and_combinable() {
    let args = parse(&["--api", "--api-token", "test-token", "--batch", "--monitor"]);
    assert!(args.api);
    assert!(args.batch);
    assert!(args.monitor);
    assert!(validate_args(&args).is_ok());
}

#[test]
fn combined_conflicts_with_batch_and_monitor() {
    assert!(try_parse(&["--combined"]).is_ok());
    assert!(try_parse(&["--combined", "--batch"]).is_err());
    assert!(try_parse(&["--combined", "--monitor"]).is_err());
}

#[test]
fn effective_modes_resolve_the_default_and_combined_alias() {
    let default = parse(&[]).effective_modes();
    assert!(default.batch);
    assert!(!default.monitor);
    assert!(!default.api);

    let monitor = parse(&["--monitor"]).effective_modes();
    assert!(!monitor.batch);
    assert!(monitor.monitor);
    assert!(!monitor.api);

    let api = parse(&["--api", "--api-token", "test-token"]).effective_modes();
    assert!(!api.batch);
    assert!(!api.monitor);
    assert!(api.api);

    let api_with_monitor =
        parse(&["--api", "--api-token", "test-token", "--monitor"]).effective_modes();
    assert!(!api_with_monitor.batch);
    assert!(api_with_monitor.monitor);
    assert!(api_with_monitor.api);

    let combined = parse(&["--combined"]).effective_modes();
    assert!(combined.batch);
    assert!(combined.monitor);
    assert!(!combined.api);

    let all =
        parse(&["--api", "--api-token", "test-token", "--batch", "--monitor"]).effective_modes();
    assert!(all.batch);
    assert!(all.monitor);
    assert!(all.api);
}

#[test]
fn api_mode_requires_a_token_and_all_modes_require_nonzero_concurrency() {
    assert!(validate_args(&parse(&["--api", "--api-token", ""])).is_err());
    assert!(validate_args(&parse(&["--max-concurrent", "0"])).is_err());
    assert!(validate_args(&parse(&["--monitor", "--max-concurrent", "0"])).is_err());
    assert!(
        validate_args(&parse(&[
            "--api",
            "--api-token",
            "test-token",
            "--max-concurrent",
            "0",
        ]))
        .is_err()
    );
    assert!(validate_args(&parse(&["--api", "--api-token", "test-token"])).is_ok());
    assert!(try_parse(&["--api-bind", "not-an-address"]).is_err());
}

#[test]
fn smart_search_poll_interval_defaults_to_60_and_is_overridable() {
    assert_eq!(parse(&[]).smart_search_poll_interval, 60);
    assert_eq!(
        parse(&["--smart-search-poll-interval", "15"]).smart_search_poll_interval,
        15
    );
    assert!(try_parse(&["--smart-search-poll-interval", "not-a-number"]).is_err());
}

#[test]
fn smart_search_progress_log_interval_defaults_to_300_and_is_overridable() {
    assert_eq!(parse(&[]).smart_search_progress_log_interval, 300);
    assert_eq!(
        parse(&["--smart-search-progress-log-interval", "30"]).smart_search_progress_log_interval,
        30
    );
    assert!(try_parse(&["--smart-search-progress-log-interval", "soon"]).is_err());
}

#[test]
fn api_max_assets_defaults_to_100_and_is_overridable() {
    assert_eq!(parse(&[]).api_max_assets, 100);
    assert_eq!(
        parse(&[
            "--api",
            "--api-token",
            "test-token",
            "--api-max-assets",
            "5"
        ])
        .api_max_assets,
        5
    );
    assert!(try_parse(&["--api-max-assets", "not-a-number"]).is_err());
}

#[test]
fn api_max_body_size_defaults_to_64_kib_and_is_overridable() {
    assert_eq!(parse(&[]).api_max_body_size, 64 * 1024);
    assert_eq!(
        parse(&[
            "--api",
            "--api-token",
            "test-token",
            "--api-max-body-size",
            "128"
        ])
        .api_max_body_size,
        128
    );
    assert!(try_parse(&["--api-max-body-size", "not-a-number"]).is_err());
}

#[test]
fn unknown_enum_values_are_rejected() {
    assert!(try_parse(&["--interface", "not-an-interface"]).is_err());
    assert!(try_parse(&["--overwrite-policy", "sometimes"]).is_err());
}

#[test]
fn validation_accepts_batch_and_monitor_together() {
    assert!(validate_args(&parse(&["--batch", "--monitor"])).is_ok());
}

#[test]
fn validation_rejects_excessive_processing_concurrency() {
    let excessive = usize::MAX.to_string();
    assert!(validate_args(&parse(&["--max-concurrent", &excessive])).is_err());
}

#[test]
fn validation_rejects_zero_poll_interval_only_for_monitoring() {
    for monitor_flag in ["--monitor", "--combined"] {
        assert!(validate_args(&parse(&[monitor_flag, "--api-poll-interval", "0"])).is_err());
    }
    assert!(validate_args(&parse(&["--batch", "--api-poll-interval", "0"])).is_ok());
}

#[test]
fn video_options_accept_multiple_hosts_and_large_byte_limits() {
    let args = parse(&[
        "--video-hosts",
        "http://localhost:8080,https://example.com/model-gateway/",
        "--video-model-name",
        "custom-video-model",
        "--video-api-key",
        "test-video-key",
        "--video-prompt",
        "Describe this clip.",
        "--video-max-concurrent",
        "2",
        "--video-max-bytes",
        "4294967296",
    ]);
    assert_eq!(
        args.video_hosts,
        [
            "http://localhost:8080",
            "https://example.com/model-gateway/"
        ]
    );
    assert_eq!(args.video_model_name, "custom-video-model");
    assert_eq!(args.video_api_key.as_deref(), Some("test-video-key"));
    assert_eq!(args.video_prompt, "Describe this clip.");
    assert_eq!(args.video_max_concurrent, 2_usize);
    assert_eq!(args.video_max_bytes, 1_u64 << 32_u32);
    validate_args(&args).expect("video hosts may include a reverse-proxy base path");
}

#[test]
fn video_host_validation_rejects_invalid_urls_without_disclosing_credentials() {
    for host in [
        "",
        "http://[",
        "ftp://example.com",
        "https://example.com?key=sentinel-password",
        "https://example.com#sentinel-password",
        "https://example.com/v1/",
        "https://example.com,,https://other.example.com",
        "https://user:sentinel-password@example.com",
    ] {
        let args = parse(&["--video-hosts", host]);
        let error = validate_args(&args).expect_err("invalid video host should fail startup");
        assert!(!error.to_string().contains("sentinel-password"));
    }
}

#[test]
fn video_limits_are_validated_only_when_video_hosts_are_configured() {
    let excessive_concurrency = usize::MAX.to_string();
    for (flag, value) in [
        ("--video-model-name", " "),
        ("--video-prompt", " "),
        ("--video-max-concurrent", "0"),
        ("--video-max-concurrent", excessive_concurrency.as_str()),
        ("--video-max-bytes", "0"),
    ] {
        let disabled = parse(&[flag, value]);
        validate_args(&disabled).expect("unused video settings should not block image analysis");
        let enabled = parse(&["--video-hosts", "http://localhost:8080", flag, value]);
        assert!(validate_args(&enabled).is_err(), "{flag} accepted {value}");
    }
}

#[test]
fn queue_capacity_defaults_to_100_and_allows_unbounded_zero() {
    assert_eq!(parse(&[]).queue_capacity, 100);
    assert_eq!(parse(&["--queue-capacity", "0"]).queue_capacity, 0);
    assert!(
        validate_args(&parse(&[
            "--api",
            "--api-token",
            "test-token",
            "--api-max-assets",
            "10",
            "--queue-capacity",
            "5",
        ]))
        .is_ok()
    );
    assert!(
        validate_args(&parse(&[
            "--api",
            "--api-token",
            "test-token",
            "--queue-capacity",
            "0",
        ]))
        .is_ok()
    );
    assert!(try_parse(&["--queue-capacity", "many"]).is_err());
}
