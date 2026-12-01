use chrono::{DateTime, Utc};
use reqwest::blocking::{Client, Response};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::io::Read;
use std::time::{Duration, Instant, SystemTime};
use uuid::Uuid;

const BASE_URL: &str = "https://issue-intake.firefungames.workers.dev";
pub(crate) const PROJECT: &str = "vardr";
pub(crate) const MAX_BODY: usize = 65_536;
pub(crate) const MAX_LOGS: usize = 50_000;
const CHALLENGE_LIFETIME: Duration = Duration::from_secs(5 * 60);
const CHALLENGE_FALLBACK_BUDGET: Duration = Duration::from_secs(270);

pub(crate) fn version() -> &'static str {
    let version = env!("CARGO_PKG_VERSION");
    version.strip_prefix(['v', 'V']).unwrap_or(version)
}

pub(crate) fn os() -> String {
    format!("{} {}", std::env::consts::OS, std::env::consts::ARCH)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub(crate) struct Draft {
    pub report_id: Uuid,
    pub summary: Option<String>,
    pub message: String,
    pub reply_to: Option<String>,
    pub include_logs: bool,
    pub preview_id: Option<Uuid>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Report {
    report_id: Uuid,
    project: &'static str,
    app_version: &'static str,
    os: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    summary: Option<String>,
    message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    reply_to: Option<String>,
    include_logs: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    logs: Option<String>,
}

impl Report {
    pub(crate) fn prepare(draft: Draft, logs: Option<String>) -> Result<Self, Failure> {
        let summary = trimmed(draft.summary);
        let message = draft.message.trim().to_owned();
        let reply_to = trimmed(draft.reply_to);
        if draft.report_id.get_version() != Some(uuid::Version::Random)
            || draft.report_id.get_variant() != uuid::Variant::RFC4122
        {
            return Err(invalid("The report ID must be a version 4 UUID."));
        }
        if summary
            .as_ref()
            .is_some_and(|s| s.contains(['\r', '\n']) || s.encode_utf16().count() > 160)
        {
            return Err(invalid(
                "The summary must fit on one line and be at most 160 characters.",
            ));
        }
        if message.is_empty() || message.encode_utf16().count() > 4000 {
            return Err(invalid(
                "Enter a description between 1 and 4,000 characters.",
            ));
        }
        if reply_to.as_deref().is_some_and(|email| !valid_email(email)) {
            return Err(invalid(
                "Enter one valid reply email address or leave it blank.",
            ));
        }
        if draft.include_logs && logs.is_none() {
            return Err(Failure::new(
                "preview_unavailable",
                "The diagnostic preview is no longer available. Review a new preview or turn off diagnostics before submitting.",
                0,
            ));
        }
        let report = Self {
            report_id: draft.report_id,
            project: PROJECT,
            app_version: version(),
            os: os(),
            summary,
            message,
            reply_to,
            include_logs: draft.include_logs,
            logs: logs.filter(|_| draft.include_logs),
        };
        // Validate the details before asking for a challenge. Check again with
        // the real token and nonce, since both count toward the wire limit.
        report.body("", "")?;
        Ok(report)
    }

    fn body(&self, token: &str, nonce: &str) -> Result<Vec<u8>, Failure> {
        #[derive(Serialize)]
        #[serde(rename_all = "camelCase")]
        struct Payload<'a> {
            #[serde(flatten)]
            report: &'a Report,
            challenge_token: &'a str,
            challenge_nonce: &'a str,
        }
        if self.logs.as_ref().is_some_and(|logs| logs.len() > MAX_LOGS) {
            return Err(too_large());
        }
        let body = serde_json::to_vec(&Payload {
            report: self,
            challenge_token: token,
            challenge_nonce: nonce,
        })
        .map_err(|_| invalid("The report could not be encoded."))?;
        if body.len() > MAX_BODY {
            return Err(too_large());
        }
        Ok(body)
    }
}

fn trimmed(value: Option<String>) -> Option<String> {
    value.map(|s| s.trim().to_owned()).filter(|s| !s.is_empty())
}

fn valid_email(email: &str) -> bool {
    if email.len() > 254 {
        return false;
    }
    let Some((local, domain)) = email.split_once('@') else {
        return false;
    };
    !local.is_empty()
        && local
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b".!#$%&'*+-/=?^_`{|}~".contains(&c))
        && domain.contains('.')
        && domain.split('.').all(|label| {
            !label.is_empty()
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || c == b'-')
        })
}

#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub(crate) enum Status {
    Running,
    Cancelled,
    Submitted,
    Failed(Failure),
}

#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Failure {
    error: &'static str,
    message: &'static str,
    retry_after_seconds: u64,
}

impl Failure {
    pub(crate) fn new(
        error: &'static str,
        message: &'static str,
        retry_after_seconds: u64,
    ) -> Self {
        Self {
            error,
            message,
            retry_after_seconds,
        }
    }

    pub(crate) fn shared_retry_delay(&self) -> Option<(&'static str, u64)> {
        (self.retry_after_seconds > 0
            && matches!(
                self.error,
                "rate_limited" | "report_pending" | "delivery_failed" | "service_unavailable"
            ))
        .then_some((self.error, self.retry_after_seconds))
    }
}

fn invalid(message: &'static str) -> Failure {
    Failure::new("invalid_report", message, 0)
}

fn too_large() -> Failure {
    Failure::new(
        "body_too_large",
        "This report is too large to send. Shorten the description or turn off diagnostics.",
        0,
    )
}

fn network_error() -> Failure {
    Failure::new(
        "network_error",
        "The report service could not be reached or its response was lost. Retry with the same details to check whether it was received.",
        0,
    )
}

struct Challenge {
    token: String,
    difficulty: u8,
    deadline: Instant,
}

impl Challenge {
    fn expired(&self) -> bool {
        Instant::now() >= self.deadline
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Proof {
    Solved(String),
    Cancelled,
    Expired,
}

fn has_leading_zero_bits(digest: &[u8; 32], difficulty: u8) -> bool {
    let whole_bytes = usize::from(difficulty / 8);
    let remaining_bits = difficulty % 8;
    digest[..whole_bytes].iter().all(|&byte| byte == 0)
        && (remaining_bits == 0 || digest[whole_bytes].leading_zeros() >= u32::from(remaining_bits))
}

fn solve(challenge: &Challenge, cancelled: &impl Fn() -> bool) -> Proof {
    let mut prefix = Sha256::new();
    prefix.update(challenge.token.as_bytes());
    prefix.update(b":");
    for nonce in 0_u64.. {
        if nonce % 512 == 0 {
            if cancelled() {
                return Proof::Cancelled;
            }
            if challenge.expired() {
                return Proof::Expired;
            }
        }
        let mut decimal = itoa::Buffer::new();
        let candidate = decimal.format(nonce);
        let mut hash = prefix.clone();
        hash.update(candidate.as_bytes());
        if challenge.difficulty == 0
            || has_leading_zero_bits(&hash.finalize().into(), challenge.difficulty)
        {
            return Proof::Solved(candidate.to_owned());
        }
    }
    unreachable!("an unbounded nonce search")
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Receipt {
    ok: bool,
    report_id: Option<Uuid>,
    error: Option<String>,
    retry_after_seconds: Option<u64>,
}

struct Intake {
    client: Client,
    base_url: String,
}

impl Intake {
    fn new(base_url: &str) -> reqwest::Result<Self> {
        Ok(Self {
            client: Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .retry(reqwest::retry::never())
                .timeout(Duration::from_secs(15))
                .build()?,
            base_url: base_url.into(),
        })
    }

    fn submit(&self, report: &Report, cancelled: impl Fn() -> bool) -> Result<Status, Failure> {
        let mut replaced_expired = false;
        let mut retried_invalid = false;
        loop {
            if cancelled() {
                return Ok(Status::Cancelled);
            }
            let challenge = self.challenge();
            if cancelled() {
                return Ok(Status::Cancelled);
            }
            let challenge = challenge?;
            let body = match solve(&challenge, &cancelled) {
                Proof::Solved(nonce) => Some(report.body(&challenge.token, &nonce)?),
                Proof::Expired => None,
                Proof::Cancelled => return Ok(Status::Cancelled),
            };
            if cancelled() {
                return Ok(Status::Cancelled);
            }
            let Some(body) = body.filter(|_| !challenge.expired()) else {
                if replaced_expired {
                    return Err(Failure::new(
                        "expired_challenge",
                        "The report challenge expired. Retry to get a new challenge.",
                        0,
                    ));
                }
                replaced_expired = true;
                continue;
            };
            // Once the POST starts, return its receipt even if the user requests
            // cancellation. The service may already have accepted the report.
            let (status, retry_after, receipt) = read_response(
                self.client
                    .post(format!("{}/v1/reports", self.base_url))
                    .header(reqwest::header::CONTENT_TYPE, "application/json")
                    .body(body)
                    .send()
                    .map_err(|_| network_error())?,
            );
            if matches!(status, 200 | 201)
                && receipt.ok
                && receipt.report_id == Some(report.report_id)
            {
                return Ok(Status::Submitted);
            }
            if status == 400
                && receipt.error.as_deref() == Some("invalid_challenge")
                && !retried_invalid
            {
                retried_invalid = true;
                continue;
            }
            return Err(failure(status, retry_after, &receipt));
        }
    }

    fn challenge(&self) -> Result<Challenge, Failure> {
        let requested_at = Instant::now();
        let mut response = self
            .client
            .get(format!("{}/v1/challenge", self.base_url))
            .send()
            .map_err(|_| network_error())?;
        if !response.status().is_success() {
            let (status, retry_after, receipt) = read_response(response);
            return Err(failure(status, retry_after, &receipt));
        }
        let server_time = response_date(&response).map(DateTime::<Utc>::from);
        let invalid_challenge = || {
            Failure::new(
                "invalid_challenge",
                "The report service returned an invalid challenge. Try again.",
                0,
            )
        };
        let mut bytes = Vec::new();
        (&mut response)
            .take(MAX_BODY as u64 + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| network_error())?;
        if bytes.len() > MAX_BODY {
            return Err(invalid_challenge());
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct WireChallenge {
            token: String,
            difficulty: u8,
            expires_at: DateTime<Utc>,
        }
        let challenge: WireChallenge =
            serde_json::from_slice(&bytes).map_err(|_| invalid_challenge())?;
        if challenge.token.is_empty() || challenge.difficulty > 24 {
            return Err(invalid_challenge());
        }
        // Anchor the service's wall-clock expiry to the start of our request.
        // This leaves room for network time and avoids client clock skew.
        let remaining = server_time.map_or(CHALLENGE_FALLBACK_BUDGET, |server_time| {
            (challenge.expires_at - server_time)
                .to_std()
                .unwrap_or_default()
                .min(CHALLENGE_LIFETIME)
        });
        Ok(Challenge {
            token: challenge.token,
            difficulty: challenge.difficulty,
            deadline: requested_at + remaining,
        })
    }
}

pub(crate) fn submit(report: &Report, cancelled: impl Fn() -> bool) -> Status {
    Intake::new(BASE_URL)
        .map_err(|_| network_error())
        .and_then(|intake| intake.submit(report, cancelled))
        .unwrap_or_else(Status::Failed)
}

fn parse_retry_after(value: &str, now: SystemTime) -> Option<u64> {
    value.parse().ok().or_else(|| {
        let delay = httpdate::parse_http_date(value)
            .ok()?
            .duration_since(now)
            .unwrap_or_default();
        Some(delay.as_secs() + u64::from(delay.subsec_nanos() != 0))
    })
}

fn response_date(response: &Response) -> Option<SystemTime> {
    let date = response.headers().get(reqwest::header::DATE)?;
    httpdate::parse_http_date(date.to_str().ok()?).ok()
}

fn read_response(response: Response) -> (u16, Option<u64>, Receipt) {
    let status = response.status().as_u16();
    let retry_after = response
        .headers()
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|h| h.to_str().ok())
        .and_then(|value| {
            parse_retry_after(
                value,
                response_date(&response).unwrap_or_else(SystemTime::now),
            )
        });
    // A proxy can return HTML or truncate the response. HTTP status and
    // Retry-After still carry meaning without a decodable receipt.
    let mut bytes = Vec::new();
    let receipt = if response.take(8193).read_to_end(&mut bytes).is_ok() && bytes.len() <= 8192 {
        serde_json::from_slice(&bytes).unwrap_or_default()
    } else {
        Receipt::default()
    };
    (status, retry_after, receipt)
}

fn failure(status: u16, retry_after: Option<u64>, receipt: &Receipt) -> Failure {
    let wait = retry_after.or(receipt.retry_after_seconds);
    match (status, receipt.error.as_deref()) {
        (400, Some("invalid_challenge")) => Failure::new(
            "invalid_challenge",
            "The report challenge was rejected. Retry to get a new challenge.",
            0,
        ),
        (400, Some("invalid_json")) => Failure::new(
            "invalid_json",
            "The report service could not read this request. Check the report and try again.",
            0,
        ),
        (400, _) => invalid("The report details were rejected. Check the fields and try again."),
        (409, Some("report_id_conflict")) => Failure::new(
            "report_id_conflict",
            "This report ID belongs to an unresolved submission with different details. You can try the original details or start a separate report.",
            0,
        ),
        (409, _) => Failure::new(
            "report_pending",
            "This report is still being processed. Retry when the wait ends to check the same report.",
            wait.unwrap_or(30),
        ),
        (413, _) => too_large(),
        (415, _) => Failure::new(
            "unsupported_media_type",
            "The report service rejected the request format. You can copy the report or open the public GitHub Issues tracker.",
            0,
        ),
        (429, Some("duplicate_report")) => Failure::new(
            "duplicate_report",
            "An identical report was recently submitted or is still being processed.",
            wait.unwrap_or(0),
        ),
        (429, _) => Failure::new(
            "rate_limited",
            "Too many report requests. Try again when the wait ends.",
            wait.unwrap_or(30),
        ),
        (502, _) => Failure::new(
            "delivery_failed",
            "The report service could not confirm delivery. Try again when the wait ends.",
            wait.unwrap_or(30).max(30),
        ),
        (503, _) => Failure::new(
            "service_unavailable",
            "The report service is temporarily unavailable. Try again with the same details.",
            wait.unwrap_or(0),
        ),
        (200 | 201, _) => network_error(),
        _ => Failure::new(
            "unexpected_response",
            "The report service returned an unexpected HTTP response. Try again with the same details.",
            0,
        ),
    }
}

#[cfg(test)]
mod tests;
