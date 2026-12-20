use axum::{Json, Router, http::StatusCode, routing::post};
use bytes::Bytes;
use immich_analyze::{args::Interface, error::AnalysisError, host_manager::HostManager};
use serde_json::{Value, json};
use std::{
    error::Error,
    io::Cursor,
    num::NonZeroU32,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use uuid::Uuid;

const HOST_A: &str = "http://a.example.com:11434";
const HOST_B: &str = "http://b.example.com:11434";

fn manager(hosts: &[&str], unavailable_duration: Duration) -> HostManager {
    HostManager::new(
        hosts.iter().map(|host| (*host).to_owned()).collect(),
        Interface::Ollama,
        reqwest::Client::new(),
        "test-model".to_owned(),
        5,
        Some(NonZeroU32::new(1).expect("a positive retry limit")),
        Duration::from_millis(1),
        unavailable_duration,
        None,
        0,
    )
}

#[test]
fn model_lists_are_read_from_the_interface_specific_field() {
    let ollama = json!({"models": [{"name": "qwen3-vl:latest"}, {"name": "llava:7b"}]});
    let openai = json!({"data": [{"id": "vendor/qwen3-vl"}]});

    assert_eq!(
        Interface::Ollama.model_names(&ollama),
        ["qwen3-vl:latest", "llava:7b"]
    );
    assert_eq!(
        Interface::OpenRouter.model_names(&openai),
        ["vendor/qwen3-vl"]
    );
    assert_eq!(
        Interface::Ollama.model_names(&json!({})),
        [] as [std::string::String; 0]
    );
}

#[test]
fn responses_are_read_from_the_interface_specific_field() {
    assert_eq!(
        Interface::Ollama.parse_response(&json!({"message": {"content": " a cat "}})),
        Some(" a cat ")
    );
    assert_eq!(
        Interface::Llamacpp
            .parse_response(&json!({"choices": [{"message": {"content": " a dog "}}]})),
        Some(" a dog ")
    );
}

#[test]
fn unusable_responses_yield_no_content() {
    assert_eq!(Interface::Ollama.parse_response(&json!({})), None);
    assert_eq!(
        Interface::Ollama.parse_response(&json!({"message": {"content": 42_i32}})),
        None
    );
    assert_eq!(
        Interface::Llamacpp.parse_response(&json!({"choices": []})),
        None
    );
    assert_eq!(
        Interface::Llamacpp.parse_response(&json!({"choices": [{"message": {}}]})),
        None
    );
}

#[test]
fn only_openrouter_reports_permanent_content_policy_blocks() {
    let blocked = json!({"error": {"code": 400_i32, "message": "PROHIBITED_CONTENT"}});

    assert_eq!(
        Interface::OpenRouter
            .permanent_rejection_message(&blocked)
            .as_deref(),
        Some("PROHIBITED_CONTENT")
    );
    assert_eq!(
        Interface::OpenRouter
            .permanent_rejection_message(&json!({"error": "content policy violation"}))
            .as_deref(),
        Some("content policy violation")
    );
    assert_eq!(
        Interface::OpenRouter
            .permanent_rejection_message(&json!({"error": {"message": "  blocked content  "}}))
            .as_deref(),
        Some("blocked content")
    );
    assert!(
        Interface::Ollama
            .permanent_rejection_message(&blocked)
            .is_none()
    );
    assert!(
        Interface::Llamacpp
            .permanent_rejection_message(&blocked)
            .is_none()
    );
}

#[test]
fn transient_and_unrelated_failures_are_not_permanent_blocks() {
    let openrouter = Interface::OpenRouter;

    assert!(
        openrouter
            .permanent_rejection_message(&json!({"error": {"message": "rate limit reached"}}))
            .is_none()
    );
    assert!(
        openrouter
            .permanent_rejection_message(&json!({"error": {"message": "something odd"}}))
            .is_none()
    );
    assert!(
        openrouter
            .permanent_rejection_message(&json!({"message": "prohibited content"}))
            .is_none()
    );
    assert!(
        openrouter
            .permanent_rejection_message(&json!({"error": 42_i32}))
            .is_none()
    );
}

#[test]
fn the_first_configured_host_is_used_while_everything_is_healthy() {
    let host_manager = manager(&[HOST_A, HOST_B], Duration::from_secs(60));

    assert_eq!(
        host_manager
            .get_available_host()
            .expect("a host is available"),
        HOST_A
    );
}

#[test]
fn hosts_marked_unavailable_are_skipped() {
    let host_manager = manager(&[HOST_A, HOST_B], Duration::from_secs(60));

    host_manager.mark_host_unavailable(HOST_A);

    assert_eq!(
        host_manager
            .get_available_host()
            .expect("the healthy host is used"),
        HOST_B
    );
}

#[test]
fn the_least_recently_unavailable_host_is_tried_when_all_are_down() {
    let host_manager = manager(&[HOST_A, HOST_B], Duration::from_secs(60));

    host_manager.mark_host_unavailable(HOST_B);
    std::thread::sleep(Duration::from_millis(5));
    host_manager.mark_host_unavailable(HOST_A);

    assert_eq!(
        host_manager
            .get_available_host()
            .expect("b host is retried"),
        HOST_B
    );
}

#[test]
fn unavailability_expires_once_the_window_has_passed() {
    let host_manager = manager(&[HOST_A, HOST_B], Duration::ZERO);

    host_manager.mark_host_unavailable(HOST_A);

    assert_eq!(
        host_manager
            .get_available_host()
            .expect("the entry expired"),
        HOST_A
    );
}

#[test]
fn permanently_unavailable_hosts_are_never_selected_again() {
    let host_manager = manager(&[HOST_A], Duration::from_secs(60));

    host_manager.mark_host_unavailable_forever(HOST_A);

    assert!(matches!(
        host_manager.get_available_host(),
        Err(AnalysisError::AllHostsUnavailable)
    ));
}

#[test]
fn permanent_unavailability_outranks_the_retry_fallback() {
    let host_manager = manager(&[HOST_A, HOST_B], Duration::from_secs(60));

    host_manager.mark_host_unavailable_forever(HOST_A);
    host_manager.mark_host_unavailable(HOST_B);

    assert_eq!(
        host_manager
            .get_available_host()
            .expect("the healthy host is used"),
        HOST_B
    );
}

#[tokio::test]
async fn missing_host_configuration_is_reported_instead_of_requested() {
    let host_manager = manager(&[], Duration::from_secs(60));

    assert!(matches!(
        host_manager.get_available_host(),
        Err(AnalysisError::AllHostsUnavailable)
    ));
    assert!(matches!(
        host_manager
            .check_model_available_and_mark_unavailable_hosts()
            .await,
        Err(AnalysisError::NoHostsConfigured)
    ));
}

#[tokio::test]
async fn analysis_rejects_undecodable_images_before_contacting_any_host() {
    let host_manager = manager(&[HOST_A], Duration::from_secs(60));

    let error = host_manager
        .analyze_image(
            Bytes::from_static(b"not an image"),
            "describe",
            Uuid::from_u128(1),
        )
        .await
        .expect_err("an undecodable image is rejected during encoding");

    assert!(matches!(error, AnalysisError::ProcessingError { .. }));
}

async fn serve_completions(
    routes: Router,
) -> Result<(String, tokio::task::JoinHandle<()>), std::io::Error> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let host = format!("http://{}", listener.local_addr()?);
    let server = tokio::spawn(async move {
        axum::serve(listener, routes).await.expect("mock server");
    });
    Ok((host, server))
}

fn video_manager(host: String, attempts: u32) -> Result<HostManager, reqwest::Error> {
    Ok(HostManager::new(
        vec![host],
        Interface::Llamacpp,
        reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(2))
            .build()?,
        "fixture".to_owned(),
        2,
        NonZeroU32::new(attempts),
        Duration::ZERO,
        Duration::from_secs(10),
        None,
        0,
    ))
}

#[tokio::test]
async fn truncated_video_is_rejected_without_changing_image_completion_behavior()
-> Result<(), Box<dyn Error>> {
    let routes = Router::new().route(
        "/v1/chat/completions",
        post(|Json(body): Json<Value>| async move {
            if body.pointer("/messages/0/content/0/video_url").is_some() {
                assert_eq!(
                    body.pointer("/mm_processor_kwargs/use_audio_in_video")
                        .and_then(Value::as_bool),
                    Some(true),
                );
            }
            Json(json!({
                "choices": [{"message": {"content": "partial model output"}, "finish_reason": "length"}]
            }))
        }),
    );
    let (host, server) = serve_completions(routes).await?;
    let manager = video_manager(host, 1)?;
    let media = tempfile::NamedTempFile::new()?;
    tokio::fs::write(media.path(), b"transport fixture bytes").await?;
    let asset_id = Uuid::from_u128(42);

    let video = manager
        .analyze_video_chunk(asset_id, media.path(), "Describe", true)
        .await;
    assert!(matches!(
        video,
        Err(AnalysisError::ProcessingError { asset_id: rejected, error })
            if rejected == asset_id && error.contains("finish_reason=length")
    ));

    let mut image_png = Cursor::new(Vec::new());
    image::DynamicImage::new_rgb8(2, 2).write_to(&mut image_png, image::ImageFormat::Png)?;
    let image = manager
        .analyze_image(Bytes::from(image_png.into_inner()), "Describe", asset_id)
        .await?;
    assert_eq!(image.asset_id, asset_id);
    assert_eq!(image.description, "partial model output");
    server.abort();
    Ok(())
}

#[tokio::test]
async fn transient_video_failure_retries_the_same_media_payload() -> Result<(), Box<dyn Error>> {
    let requests = Arc::new(AtomicUsize::new(0));
    let request_count = Arc::clone(&requests);
    let routes = Router::new().route(
        "/v1/chat/completions",
        post(move |Json(body): Json<Value>| {
            let seen = Arc::clone(&request_count);
            async move {
                assert_eq!(
                    body.pointer("/messages/0/content/0/video_url/url")
                        .and_then(Value::as_str),
                    Some("data:video/mp4;base64,bXBk"),
                );
                assert_eq!(
                    body.pointer("/mm_processor_kwargs/use_audio_in_video")
                        .and_then(Value::as_bool),
                    Some(false),
                );
                if seen.fetch_add(1, Ordering::Relaxed) == 0 {
                    (
                        StatusCode::SERVICE_UNAVAILABLE,
                        Json(json!({"error": "try again"})),
                    )
                } else {
                    (
                        StatusCode::OK,
                        Json(json!({
                            "choices": [{"message": {"content": "  segment description  "}, "finish_reason": "stop"}]
                        })),
                    )
                }
            }
        }),
    );
    let (host, server) = serve_completions(routes).await?;
    let manager = video_manager(host, 2)?;
    let media = tempfile::NamedTempFile::new()?;
    tokio::fs::write(media.path(), b"mpd").await?;
    let asset_id = Uuid::from_u128(43);

    let result = manager
        .analyze_video_chunk(asset_id, media.path(), "Describe", false)
        .await?;
    assert_eq!(result.asset_id, asset_id);
    assert_eq!(result.description, "segment description");
    assert_eq!(requests.load(Ordering::Relaxed), 2);
    server.abort();
    Ok(())
}
