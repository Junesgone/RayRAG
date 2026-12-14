//! Minimal AWS SigV4 signing, STS AssumeRole and shared Bedrock helpers.
//!
//! Used by Bedrock rerank (`bedrock-agent-runtime`) and Bedrock embeddings
//! (`bedrock-runtime`); credentials come from the provider key (static keys or
//! `iam_role`) or ambient `AWS_*` environment variables (`assume_role`).

use crate::Result;
use hmac::{Hmac, Mac};
use sha2::{Digest, Sha256};

const AWS_GUIDANCE: &str =
    "Check the AWS region, auth mode, credentials/role permissions and network access, then retry.";

/// AWS credentials resolved from a Bedrock JSON key, the environment, or STS.
#[derive(Debug, Clone)]
pub struct AwsCredentials {
    pub region: String,
    pub access_key: String,
    pub secret_key: String,
    pub session_token: Option<String>,
}

pub fn env_credentials(region: &str, mode: &str) -> Result<AwsCredentials> {
    let access_key = std::env::var("AWS_ACCESS_KEY_ID")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| {
            anyhow::anyhow!("Bedrock {mode} requires AWS_ACCESS_KEY_ID in the environment")
        })?;
    let secret_key = std::env::var("AWS_SECRET_ACCESS_KEY")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| {
            anyhow::anyhow!("Bedrock {mode} requires AWS_SECRET_ACCESS_KEY in the environment")
        })?;
    let session_token = std::env::var("AWS_SESSION_TOKEN")
        .ok()
        .filter(|value| !value.trim().is_empty());
    Ok(AwsCredentials {
        region: region.to_string(),
        access_key,
        secret_key,
        session_token,
    })
}

/// Exchange ambient AWS credentials for temporary role credentials through
/// STS `AssumeRole` (upstream `iam_role` mode, `RoleSessionName=BedrockSession`).
pub async fn assume_role(region: &str, role_arn: &str) -> Result<AwsCredentials> {
    let base = env_credentials(region, "iam_role")?;
    let body = format!(
        "Action=AssumeRole&Version=2011-06-15&RoleArn={}&RoleSessionName=BedrockSession",
        percent_encode(role_arn)
    );
    let url = format!("https://sts.{}.amazonaws.com/", region);
    let client = crate::common::cmd_timeout::model_client_for(&url);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or_default();
    let headers = sigv4_headers(
        "POST",
        &url,
        &region,
        "sts",
        &base,
        body.as_bytes(),
        now,
        "application/x-www-form-urlencoded",
    )?;
    let mut request = client.post(&url);
    for (name, value) in &headers {
        request = request.header(name, value);
    }
    let response = request.body(body).send().await.map_err(|error| {
        anyhow::anyhow!(
            "Bedrock STS AssumeRole request failed: {}. {AWS_GUIDANCE}",
            error.without_url()
        )
    })?;
    let status = response.status();
    let text = response.text().await.unwrap_or_default();
    if !status.is_success() {
        anyhow::bail!(
            "Bedrock STS AssumeRole error ({status}): {}. {AWS_GUIDANCE}",
            sts_error_message(&text)
        );
    }
    let access_key = xml_tag_value(&text, "AccessKeyId").ok_or_else(|| {
        anyhow::anyhow!("Bedrock STS AssumeRole response is missing AccessKeyId. {AWS_GUIDANCE}")
    })?;
    let secret_key = xml_tag_value(&text, "SecretAccessKey").ok_or_else(|| {
        anyhow::anyhow!(
            "Bedrock STS AssumeRole response is missing SecretAccessKey. {AWS_GUIDANCE}"
        )
    })?;
    let session_token = xml_tag_value(&text, "SessionToken").ok_or_else(|| {
        anyhow::anyhow!("Bedrock STS AssumeRole response is missing SessionToken. {AWS_GUIDANCE}")
    })?;
    Ok(AwsCredentials {
        region: region.to_string(),
        access_key,
        secret_key,
        session_token: Some(session_token),
    })
}

/// botocore `validate_region_name`: `[a-z]{2}(-gov)?-[a-z]+-\d`.
pub fn valid_region(region: &str) -> bool {
    let parts: Vec<&str> = region.split('-').collect();
    let okay = |prefix: &str, middle: &str, digit: &str| {
        prefix.len() == 2
            && prefix.chars().all(|c| c.is_ascii_lowercase())
            && !middle.is_empty()
            && middle.chars().all(|c| c.is_ascii_lowercase())
            && digit.len() == 1
            && digit.chars().all(|c| c.is_ascii_digit())
    };
    match parts.as_slice() {
        [prefix, middle, digit] => okay(prefix, middle, digit),
        [prefix, gov, middle, digit] => *gov == "gov" && okay(prefix, middle, digit),
        _ => false,
    }
}

/// AWS SigV4 headers for one HTTP POST (JSON or form body).
pub fn sigv4_headers(
    method: &str,
    url: &str,
    region: &str,
    service: &str,
    credentials: &AwsCredentials,
    body: &[u8],
    now_secs: u64,
    content_type: &str,
) -> Result<Vec<(String, String)>> {
    let parsed = url::Url::parse(url)
        .map_err(|error| anyhow::anyhow!("invalid AWS request URL {url}: {error}"))?;
    let host = parsed
        .host_str()
        .ok_or_else(|| anyhow::anyhow!("no host in AWS request URL {url}"))?;
    let host = match parsed.port() {
        Some(port) => format!("{host}:{port}"),
        None => host.to_string(),
    };
    let amz_date = amz_date_utc(now_secs);
    let date = &amz_date[..8];
    let mut headers: Vec<(String, String)> = vec![
        ("content-type".to_string(), content_type.to_string()),
        ("host".to_string(), host),
        ("x-amz-date".to_string(), amz_date.clone()),
    ];
    if let Some(token) = &credentials.session_token {
        headers.push(("x-amz-security-token".to_string(), token.clone()));
    }
    headers.sort_by(|left, right| left.0.cmp(&right.0));
    let canonical_headers: String = headers
        .iter()
        .map(|(name, value)| format!("{name}:{}\n", value.trim()))
        .collect();
    let signed_headers: String = headers
        .iter()
        .map(|(name, _)| name.as_str())
        .collect::<Vec<_>>()
        .join(";");
    let payload_hash = hex::encode(Sha256::digest(body));
    // Bedrock rerank URLs carry no query string; the canonical query is empty.
    let canonical_query = parsed.query().unwrap_or_default();
    let canonical_request = format!(
        "{method}\n{}\n{canonical_query}\n{canonical_headers}\n{signed_headers}\n{payload_hash}",
        parsed.path()
    );
    let scope = format!("{date}/{region}/{service}/aws4_request");
    let string_to_sign = format!(
        "AWS4-HMAC-SHA256\n{amz_date}\n{scope}\n{}",
        hex::encode(Sha256::digest(canonical_request.as_bytes()))
    );
    let k_date = hmac_sha256(
        format!("AWS4{}", credentials.secret_key).as_bytes(),
        date.as_bytes(),
    )?;
    let k_region = hmac_sha256(&k_date, region.as_bytes())?;
    let k_service = hmac_sha256(&k_region, service.as_bytes())?;
    let k_signing = hmac_sha256(&k_service, b"aws4_request")?;
    let signature = hex::encode(hmac_sha256(&k_signing, string_to_sign.as_bytes())?);
    headers.push((
        "authorization".to_string(),
        format!(
            "AWS4-HMAC-SHA256 Credential={}/{scope}, SignedHeaders={signed_headers}, Signature={signature}",
            credentials.access_key
        ),
    ));
    Ok(headers)
}

/// Percent-encode a form value per RFC 3986 (unreserved characters pass through).
fn percent_encode(value: &str) -> String {
    let mut encoded = String::new();
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            encoded.push(byte as char);
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    encoded
}

/// Read one XML element's text (STS AssumeRole response).
fn xml_tag_value(xml: &str, tag: &str) -> Option<String> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let start = xml.find(&open)? + open.len();
    let end = xml[start..].find(&close)? + start;
    let raw = &xml[start..end];
    let text = quick_xml::escape::unescape(raw).ok()?;
    Some(text.into_owned())
}

/// STS errors answer XML (`<Error><Code>..</Code><Message>..</Message></Error>`);
/// fall back to a bounded plain-text snippet when the body is not that shape.
fn sts_error_message(body: &str) -> String {
    if let Some(message) = xml_tag_value(body, "Message") {
        return message;
    }
    let trimmed = body.trim();
    if trimmed.is_empty() {
        "Unknown error".to_string()
    } else {
        trimmed.chars().take(200).collect()
    }
}

fn hmac_sha256(key: &[u8], data: &[u8]) -> Result<Vec<u8>> {
    let mut mac = Hmac::<Sha256>::new_from_slice(key)
        .map_err(|_| anyhow::anyhow!("invalid HMAC key for AWS signing"))?;
    mac.update(data);
    Ok(mac.finalize().into_bytes().to_vec())
}

/// Format UTC as `YYYYMMDD'T'HHMMSS'Z'` without chrono.
fn amz_date_utc(secs: u64) -> String {
    let days = secs / 86_400;
    let rem = secs % 86_400;
    let (year, month, day) = civil_from_days(days as i64);
    let hour = rem / 3600;
    let minute = (rem % 3600) / 60;
    let second = rem % 60;
    format!("{year:04}{month:02}{day:02}T{hour:02}{minute:02}{second:02}Z")
}

/// Howard Hinnant's civil-from-days algorithm (proleptic Gregorian).
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (if m <= 2 { y + 1 } else { y }, m as u32, d as u32)
}


