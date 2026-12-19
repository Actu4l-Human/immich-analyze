use crate::{
    args::OverwritePolicy, data_access::DataAccess, database::ImageAnalysisResult,
    error::ImageAnalysisError,
};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use log::warn;
use regex::Regex;
use std::{borrow::Cow, error::Error, path::Path, str::FromStr as _, sync::OnceLock};
use tokio::io::AsyncReadExt as _;
use url::Url;
use uuid::Uuid;
fn validate_video_host(host: &str) -> Result<(), ImageAnalysisError> {
    if host.trim().is_empty() {
        return Err(ImageAnalysisError::InvalidConfig {
            error: "Video host list contains an empty element".to_owned(),
        });
    }

    let url = Url::parse(host).map_err(|err| ImageAnalysisError::InvalidConfig {
        error: format!("Invalid video host URL: {}", format_error_chain(&err)),
    })?;

    match url.scheme() {
        "http" | "https" => {}
        scheme => {
            return Err(ImageAnalysisError::InvalidConfig {
                error: format!("Video host must use http or https, found {scheme}"),
            });
        }
    }

    if !url.username().is_empty() || url.password().is_some() {
        return Err(ImageAnalysisError::InvalidConfig {
            error: "Video host must not include userinfo".to_owned(),
        });
    }

    if url.query().is_some() || url.fragment().is_some() {
        return Err(ImageAnalysisError::InvalidConfig {
            error: "Video host must not include query or fragment".to_owned(),
        });
    }

    if matches!(
        url.path().rsplit('/').find(|segment| !segment.is_empty()),
        Some("v1")
    ) {
        return Err(ImageAnalysisError::InvalidConfig {
            error: "Video host must not end with /v1 because /v1/chat/completions is appended automatically".to_owned(),
        });
    }

    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OverwriteDecision {
    Skip,
    AnalyzeFresh,
    PreserveExisting(String),
}

/// Get system locale from environment variables
pub fn get_system_locale() -> String {
    std::env::var("LC_ALL")
        .or_else(|_| std::env::var("LC_MESSAGES"))
        .or_else(|_| std::env::var("LANG"))
        .map_or_else(
            |_| "en".to_owned(),
            |locale_str| {
                locale_str
                    .split('.')
                    .next()
                    .unwrap_or("en")
                    .split('_')
                    .next()
                    .unwrap_or("en")
                    .to_lowercase()
            },
        )
}

static PREVIEW_PATTERN: OnceLock<Regex> = OnceLock::new();

static UUID_PATTERN: OnceLock<Regex> = OnceLock::new();

static AI_BLOCK_PATTERN: OnceLock<Regex> = OnceLock::new();

pub fn get_ai_block_pattern() -> &'static Regex {
    AI_BLOCK_PATTERN
        .get_or_init(|| Regex::new(r"(?s)\[AI\].*?\[/AI\]").expect("Invalid AI block regex"))
}

pub fn extract_uuid_from_preview_filename(filename: &str) -> Result<Uuid, ImageAnalysisError> {
    let preview_pattern = PREVIEW_PATTERN.get_or_init(|| {
        Regex::new("([0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12})[-_]preview")
            .expect("Invalid preview filename regex")
    });
    let uuid_pattern = UUID_PATTERN.get_or_init(|| {
        Regex::new("([0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12})")
            .expect("Invalid uuid regex")
    });
    if let Some(captures) = preview_pattern.captures(filename)
        && let Some(uuid_str) = captures.get(1)
    {
        return Uuid::from_str(uuid_str.as_str()).map_err(|_| ImageAnalysisError::InvalidUuid {
            filename: filename.to_owned(),
        });
    }
    if let Some(captures) = uuid_pattern.captures(filename)
        && let Some(uuid_str) = captures.get(1)
    {
        return Uuid::from_str(uuid_str.as_str()).map_err(|_| ImageAnalysisError::InvalidUuid {
            filename: filename.to_owned(),
        });
    }
    Err(ImageAnalysisError::InvalidUuid {
        filename: filename.to_owned(),
    })
}

pub fn is_preview_filename(filename: &str) -> bool {
    filename.contains("_preview.") || filename.contains("-preview.")
}

/// Extract filename from a path, falling back to "unknown".
#[must_use]
pub fn filename_from_path(path: &Path) -> String {
    path.file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("unknown")
        .to_owned()
}

pub async fn read_image_as_base64(
    image_path: &Path,
    filename: &str,
) -> Result<String, ImageAnalysisError> {
    let metadata = tokio::fs::metadata(image_path).await.map_err(|err| {
        ImageAnalysisError::ProcessingError {
            filename: filename.to_owned(),
            error: format_error_chain(&err),
        }
    })?;
    if metadata.len() == 0 {
        return Err(ImageAnalysisError::EmptyFile {
            filename: filename.to_owned(),
        });
    }
    let mut image_file = tokio::fs::File::open(image_path).await.map_err(|err| {
        ImageAnalysisError::ProcessingError {
            filename: filename.to_owned(),
            error: format_error_chain(&err),
        }
    })?;
    let mut image_data = Vec::new();
    image_file
        .read_to_end(&mut image_data)
        .await
        .map_err(|err| ImageAnalysisError::ProcessingError {
            filename: filename.to_owned(),
            error: format_error_chain(&err),
        })?;
    Ok(STANDARD.encode(&image_data))
}

/// Check overwrite policy and return decision on how to handle the asset.
pub async fn check_overwrite_policy(
    data_access: &DataAccess,
    asset_id: &Uuid,
    overwrite_policy: OverwritePolicy,
) -> Result<OverwriteDecision, ImageAnalysisError> {
    if !data_access.asset_exists(asset_id).await? {
        return Err(ImageAnalysisError::AssetNotFound {
            asset_id: *asset_id,
        });
    }
    match overwrite_policy {
        OverwritePolicy::All => Ok(OverwriteDecision::AnalyzeFresh),
        OverwritePolicy::None => {
            if data_access.has_description(asset_id).await? {
                return Ok(OverwriteDecision::Skip);
            }
            Ok(OverwriteDecision::AnalyzeFresh)
        }
        OverwritePolicy::MissingAi => match data_access.get_description(asset_id).await {
            Ok(Some(desc)) => {
                if get_ai_block_pattern().is_match(&desc) {
                    return Ok(OverwriteDecision::Skip);
                }
                Ok(OverwriteDecision::PreserveExisting(desc))
            }
            Ok(None) => Ok(OverwriteDecision::AnalyzeFresh),
            Err(err) => Err(err),
        },
    }
}

pub async fn build_final_description(
    analysis: &ImageAnalysisResult,
    data_access: &DataAccess,
    preserve_human: bool,
    existing_description: Option<String>,
    disable_ai_wrapper: bool,
) -> Result<String, ImageAnalysisError> {
    if disable_ai_wrapper {
        return Ok(analysis.description.trim().to_owned());
    }

    let ai_wrapped = format!("[AI]\n{}\n[/AI]", analysis.description.trim());

    if !preserve_human {
        return Ok(ai_wrapped);
    }

    let mut existing = match existing_description {
        Some(desc) => desc,
        None => match data_access.get_description(&analysis.asset_id).await {
            Ok(Some(desc)) => desc,
            Ok(None) => return Ok(ai_wrapped),
            Err(err) => {
                warn!(
                    "Failed to get existing description for asset {}, cannot preserve human text: {}",
                    analysis.asset_id, err
                );
                return Err(err);
            }
        },
    };

    if let Some(block) = get_ai_block_pattern().find(&existing) {
        // Replace only the matched bytes, without interpreting prices as regex captures.
        existing.replace_range(block.range(), &ai_wrapped);
        Ok(existing)
    } else {
        Ok(format!("{}\n\n{}", existing.trim(), ai_wrapped))
    }
}

pub fn determine_locale(
    user_lang: &str,
    system_locale: &str,
    available_locales: &[Cow<'_, str>],
) -> String {
    if !user_lang.is_empty() {
        let user_locale_lower = user_lang.to_lowercase();

        if available_locales
            .iter()
            .any(|loc| loc.as_ref().eq_ignore_ascii_case(&user_locale_lower))
        {
            return user_locale_lower;
        }

        let available_locales_str = available_locales.join(", ");
        eprintln!(
            "{}",
            rust_i18n::t!(
                "autodetect.locale_not_supported",
                locale = user_locale_lower,
                available = available_locales_str
            )
        );
    }

    if available_locales
        .iter()
        .any(|loc| loc.as_ref().eq_ignore_ascii_case(system_locale))
    {
        return system_locale.to_owned();
    }
    "en".to_owned()
}

pub fn validate_args(args: &crate::args::Args) -> Result<(), Box<dyn Error>> {
    if args.combined && args.monitor {
        eprintln!("{}", rust_i18n::t!("error.incompatible_flags"));
        eprintln!("{}", rust_i18n::t!("error.combined_monitor_conflict"));
        eprintln!("{}", rust_i18n::t!("error.use_combined_or_monitor"));
        Err("incompatible flags".into())
    } else {
        if args.disable_ai_wrapper
            && args.effective_overwrite_policy() == OverwritePolicy::MissingAi
        {
            println!("{}", rust_i18n::t!("warning.disable_ai_wrapper_missing_ai"));
        }

        if args.max_concurrent == 0 || args.max_concurrent > tokio::sync::Semaphore::MAX_PERMITS {
            return Err(ImageAnalysisError::InvalidConfig {
                error: format!(
                    "Max concurrent must be between 1 and {}",
                    tokio::sync::Semaphore::MAX_PERMITS
                ),
            }
            .into());
        }

        if (args.monitor || args.combined)
            && args.data_access_mode == crate::data_access::DataAccessMode::ImmichApi
            && args.api_poll_interval == 0
        {
            return Err(ImageAnalysisError::InvalidConfig {
                error: "API poll interval must be greater than zero".to_owned(),
            }
            .into());
        }

        if args.video_hosts.is_empty() {
            return Ok(());
        }

        if args.video_model_name.trim().is_empty() {
            return Err(ImageAnalysisError::InvalidConfig {
                error: "Video model name cannot be blank when video hosts are configured"
                    .to_owned(),
            }
            .into());
        }

        if args.video_prompt.trim().is_empty() {
            return Err(ImageAnalysisError::InvalidConfig {
                error: "Video prompt cannot be blank when video hosts are configured".to_owned(),
            }
            .into());
        }

        if args.video_max_concurrent == 0 {
            return Err(ImageAnalysisError::InvalidConfig {
                error: "Video max concurrent must be greater than zero".to_owned(),
            }
            .into());
        }

        if args.video_max_bytes == 0 {
            return Err(ImageAnalysisError::InvalidConfig {
                error: "Video max bytes must be greater than zero".to_owned(),
            }
            .into());
        }

        for host in &args.video_hosts {
            validate_video_host(host)?;
        }

        Ok(())
    }
}

pub fn validate_immich_directory(path: &Path) -> Result<(), Box<dyn Error>> {
    if !path.exists() {
        return Err(format!(
            "{}",
            rust_i18n::t!(
                "error.directory_not_found",
                path = path.display().to_string()
            )
        )
        .into());
    }
    if !path.is_dir() {
        return Err(format!(
            "{}",
            rust_i18n::t!("error.not_a_directory", path = path.display().to_string())
        )
        .into());
    }
    Ok(())
}

/// Format the full error chain (including `source()`) so that serde field names
/// and byte offsets are not discarded by a bare `.to_string()`.
pub fn format_error_chain(err: &dyn Error) -> String {
    let mut msg = err.to_string();
    let mut source = err.source();
    while let Some(inner) = source {
        msg.push_str(". Caused by: ");
        msg.push_str(&inner.to_string());
        source = inner.source();
    }
    msg
}

#[cfg(test)]
mod tests {
    use super::{build_final_description, validate_args, validate_video_host};
    use crate::{
        args::Args, data_access::DataAccess, database::ImageAnalysisResult,
        error::ImageAnalysisError, immich_api::ImmichApiProvider,
    };
    use clap::Parser as _;
    use std::sync::Arc;
    use uuid::Uuid;

    #[tokio::test]
    async fn replacing_a_description_preserves_literal_prices_and_human_spacing() {
        let provider = ImmichApiProvider::new("http://127.0.0.1:1", &["fixture".to_owned()])
            .expect("valid provider");
        let access = DataAccess::new_api(Arc::new(provider));
        let result = ImageAnalysisResult {
            description: "A $15 sign and a $name label".to_owned(),
            asset_id: Uuid::nil(),
        };
        let mut existing = "Before\n[AI]\nold\n[/AI]\nAfter".to_owned();
        for _ in 0_u8..2 {
            existing = build_final_description(&result, &access, true, Some(existing), false)
                .await
                .expect("existing text is available locally");
            assert_eq!(
                existing,
                "Before\n[AI]\nA $15 sign and a $name label\n[/AI]\nAfter"
            );
        }
    }

    #[test]
    fn invalid_limits_are_rejected_before_workers_or_timers_start() {
        let batch = Args::try_parse_from(["immich-analyze", "--max-concurrent", "0"])
            .expect("numeric arguments");
        assert!(validate_args(&batch).is_err());
        let excessive = Args::try_parse_from([
            "immich-analyze",
            "--max-concurrent",
            &usize::MAX.to_string(),
        ])
        .expect("numeric arguments");
        assert!(validate_args(&excessive).is_err());

        let monitor = Args::try_parse_from([
            "immich-analyze",
            "--monitor",
            "--data-access-mode",
            "immich-api",
            "--api-poll-interval",
            "0",
        ])
        .expect("numeric arguments");
        assert!(validate_args(&monitor).is_err());
        let valid = Args::try_parse_from(["immich-analyze", "--max-retries", "0"])
            .expect("unlimited retry option");
        assert!(validate_args(&valid).is_ok());
    }

    #[test]
    fn video_host_validation_rejects_unsafe_urls_without_disclosing_credentials() {
        assert!(matches!(
            validate_video_host(""),
            Err(ImageAnalysisError::InvalidConfig { .. })
        ));
        let error = validate_video_host("http://user:sentinel-password@example.com")
            .expect_err("userinfo must be rejected");
        assert!(matches!(&error, ImageAnalysisError::InvalidConfig { .. }));
        assert!(!error.to_string().contains("sentinel-password"));
        assert!(matches!(
            validate_video_host("http://example.com/v1"),
            Err(ImageAnalysisError::InvalidConfig { .. })
        ));
    }
}
