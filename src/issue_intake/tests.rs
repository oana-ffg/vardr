use super::*;
use serde_json::{Value, json};
use std::{
    io::Write,
    thread::{self, JoinHandle},
};
use tiny_http::{Header, Method, Server};

fn draft() -> Draft {
    Draft {
        report_id: Uuid::new_v4(),
        summary: Some(" Dashboard freeze ".into()),
        message: " The dashboard froze.\nI clicked Refresh. ".into(),
        reply_to: Some(" test+vardr@example.com ".into()),
        include_logs: false,
        preview_id: None,
    }
}

fn challenge(difficulty: u8) -> Challenge {
    Challenge {
        token: "unit-test-challenge".into(),
        difficulty,
        deadline: Instant::now() + Duration::from_secs(60),
    }
}

#[test]
fn proof_counts_most_significant_bits_and_can_stop() {
    let mut digest = [0xff; 32];
    assert!(has_leading_zero_bits(&digest, 0));
    assert!(!has_leading_zero_bits(&digest, 8));
    digest[0] = 0;
    assert!(has_leading_zero_bits(&digest, 8));
    digest[1] = 0x10;
    assert!(!has_leading_zero_bits(&digest, 12));
    digest[1] = 0x0f;
    assert!(has_leading_zero_bits(&digest, 12));
    assert!(!has_leading_zero_bits(&digest, 13));

    for difficulty in [0, 8, 12] {
        let challenge = challenge(difficulty);
        let Proof::Solved(nonce) = solve(&challenge, &|| false) else {
            panic!("expected a proof")
        };
        let digest = Sha256::digest(format!("{}:{nonce}", challenge.token));
        assert!(has_leading_zero_bits(&digest.into(), difficulty));
        if difficulty == 0 {
            assert_eq!(nonce, "0");
        }
    }

    let checks = std::cell::Cell::new(0);
    assert_eq!(
        solve(&challenge(24), &|| {
            checks.set(checks.get() + 1);
            checks.get() == 2
        }),
        Proof::Cancelled
    );
    let mut expired = challenge(0);
    expired.deadline = Instant::now();
    assert_eq!(solve(&expired, &|| false), Proof::Expired);
}

#[test]
fn payload_is_strict_and_diagnostic_opt_in_is_required() {
    let input = draft();
    let report_id = input.report_id;
    let report = Report::prepare(input, Some("must never send".into())).unwrap();
    let body = report.body("test-token", "0").unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&body).unwrap(),
        json!({
            "reportId": report_id,
            "project": "vardr",
            "appVersion": env!("CARGO_PKG_VERSION"),
            "os": os(),
            "summary": "Dashboard freeze",
            "message": "The dashboard froze.\nI clicked Refresh.",
            "replyTo": "test+vardr@example.com",
            "includeLogs": false,
            "challengeToken": "test-token",
            "challengeNonce": "0",
        })
    );

    let mut draft = draft();
    draft.include_logs = true;
    draft.summary = Some(" ".into());
    draft.reply_to = None;
    let text = "Vardr information\nRecent run outcomes\n- Succeeded · 14 ms";
    let report = Report::prepare(draft, Some(text.into())).unwrap();
    let value: Value = serde_json::from_slice(&report.body("test-token", "0").unwrap()).unwrap();
    assert_eq!(value["includeLogs"], true);
    assert_eq!(value["logs"], text);
    assert!(value.get("summary").is_none());
    assert!(value.get("replyTo").is_none());
}

#[test]
fn report_validation_uses_utf16_and_rejects_non_v4_ids_and_multiline_fields() {
    let mut input = draft();
    input.message = "🦀".repeat(2000);
    input.summary = Some("🦀".repeat(80));
    assert!(Report::prepare(input, None).is_ok());

    let cases: [fn(&mut Draft); 7] = [
        |draft| draft.message = "🦀".repeat(2001),
        |draft| draft.message = " \n ".into(),
        |draft| draft.summary = Some("🦀".repeat(81)),
        |draft| draft.summary = Some("two\nlines".into()),
        |draft| draft.reply_to = Some("Display Name <test@example.com>".into()),
        |draft| draft.reply_to = Some("test@example.com,other@example.com".into()),
        |draft| draft.report_id = Uuid::nil(),
    ];
    for change in cases {
        let mut input = draft();
        change(&mut input);
        assert!(matches!(Report::prepare(input, None), Err(e) if e.error == "invalid_report"));
    }
}

#[test]
fn caps_measure_raw_logs_and_actual_serialized_bytes_separately() {
    let mut input = draft();
    input.include_logs = true;
    let report = Report::prepare(input, Some("ø".repeat(MAX_LOGS / 2))).unwrap();
    let overhead = report.body("", "0").unwrap().len();
    let token = "x".repeat(MAX_BODY - overhead);
    assert_eq!(report.body(&token, "0").unwrap().len(), MAX_BODY);
    assert_eq!(report.body(&token, "10"), Err(too_large()));

    let mut input = draft();
    input.include_logs = true;
    assert!(matches!(
        Report::prepare(input, Some("ø".repeat(MAX_LOGS / 2 + 1))),
        Err(e) if e == too_large()
    ));

    let mut input = draft();
    input.include_logs = true;
    let escaped = "\"\n".repeat(20_000);
    assert!(escaped.len() < MAX_LOGS);
    assert!(matches!(Report::prepare(input, Some(escaped)), Err(e) if e == too_large()));
}

struct Reply {
    status: u16,
    body: Value,
    headers: Vec<(&'static str, &'static str)>,
}

impl Reply {
    fn new(status: u16, body: Value) -> Self {
        Self {
            status,
            body,
            headers: Vec::new(),
        }
    }

    fn challenge(token: &str, expires_at: DateTime<Utc>) -> Self {
        Self::new(
            200,
            json!({"token": token, "difficulty": 0, "expiresAt": expires_at}),
        )
    }
}

fn serve(replies: Vec<Reply>) -> (Intake, JoinHandle<Vec<(String, Value)>>) {
    let server = Server::http(("127.0.0.1", 0)).unwrap();
    let url = format!("http://{}", server.server_addr());
    let worker = thread::spawn(move || {
        let mut requests = Vec::new();
        for reply in replies {
            let mut request = server
                .recv_timeout(Duration::from_secs(3))
                .unwrap()
                .unwrap();
            let body = if request.method() == &Method::Post {
                assert!(
                    request
                        .headers()
                        .iter()
                        .any(|header| header.field.equiv("Content-Type")
                            && header.value.as_str() == "application/json")
                );
                serde_json::from_reader(request.as_reader()).unwrap()
            } else {
                assert_eq!(request.method(), &Method::Get);
                Value::Null
            };
            requests.push((request.url().into(), body));
            let mut response = tiny_http::Response::from_string(reply.body.to_string())
                .with_status_code(reply.status);
            for (name, value) in reply.headers {
                response = response.with_header(Header::from_bytes(name, value).unwrap());
            }
            request.respond(response).unwrap();
        }
        requests
    });
    (Intake::new(&url).unwrap(), worker)
}

#[test]
fn replaces_an_expired_challenge_then_retries_one_rejected_challenge() {
    let report = Report::prepare(draft(), None).unwrap();
    let now = Utc::now();
    let expires = now + chrono::TimeDelta::minutes(1);
    let (api, requests) = serve(vec![
        Reply::challenge("expired", now - chrono::TimeDelta::seconds(1)),
        Reply::challenge("fresh", expires),
        Reply::new(400, json!({"ok":false,"error":"invalid_challenge"})),
        Reply::challenge("fresh-again", expires),
        Reply::new(
            200,
            json!({"ok":true,"reportId":report.report_id,"duplicate":true}),
        ),
    ]);
    assert_eq!(api.submit(&report, || false), Ok(Status::Submitted));
    let requests = requests.join().unwrap();
    assert_eq!(
        requests
            .iter()
            .map(|(path, _)| path.as_str())
            .collect::<Vec<_>>(),
        [
            "/v1/challenge",
            "/v1/challenge",
            "/v1/reports",
            "/v1/challenge",
            "/v1/reports"
        ]
    );
    let mut first = requests[2].1.clone();
    let last = &requests[4].1;
    assert_eq!(first["challengeToken"], "fresh");
    assert_eq!(last["challengeToken"], "fresh-again");
    first["challengeToken"] = last["challengeToken"].clone();
    assert_eq!(&first, last);
}

#[test]
fn challenge_lifetime_uses_service_time_when_the_clocks_disagree() {
    let service_time = DateTime::from_timestamp(0, 0).unwrap();
    let mut reply = Reply::challenge("clock-skew", service_time + chrono::TimeDelta::minutes(5));
    reply
        .headers
        .push(("Date", "Thu, 01 Jan 1970 00:00:00 GMT"));
    let (api, requests) = serve(vec![reply]);
    let challenge = api.challenge().unwrap();
    assert!(!challenge.expired());
    assert_eq!(solve(&challenge, &|| false), Proof::Solved("0".into()));
    requests.join().unwrap();
}

#[test]
fn challenge_without_date_uses_a_fixed_budget_despite_clock_skew() {
    let server = Server::http(("127.0.0.1", 0)).unwrap();
    let api = Intake::new(&format!("http://{}", server.server_addr())).unwrap();
    let worker = thread::spawn(move || {
        let request = server
            .recv_timeout(Duration::from_secs(3))
            .unwrap()
            .unwrap();
        assert_eq!(request.url(), "/v1/challenge");
        let body = Reply::challenge("without-date", DateTime::from_timestamp(0, 0).unwrap()).body;
        let body = body.to_string();
        let mut writer = request.into_writer();
        write!(
            writer,
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        )
        .unwrap();
        writer.flush().unwrap();
    });
    let started = Instant::now();
    let challenge = api.challenge().unwrap();
    let budget = Duration::from_secs(270);
    assert!(challenge.deadline >= started + budget);
    assert!(challenge.deadline <= Instant::now() + budget);
    worker.join().unwrap();
}

#[test]
fn stops_after_second_invalid_challenge_and_never_automatically_retries_pending() {
    let report = Report::prepare(draft(), None).unwrap();
    let expiry = Utc::now() + chrono::TimeDelta::minutes(1);
    let rejected = || Reply::new(400, json!({"ok":false,"error":"invalid_challenge"}));
    let (api, requests) = serve(vec![
        Reply::challenge("one", expiry),
        rejected(),
        Reply::challenge("two", expiry),
        rejected(),
    ]);
    assert!(matches!(api.submit(&report, || false), Err(e) if e.error == "invalid_challenge"));
    assert_eq!(requests.join().unwrap().len(), 4);

    let (api, requests) = serve(vec![
        Reply::challenge("token", expiry),
        Reply {
            status: 409,
            body: json!({"ok":false,"error":"report_pending","retryAfterSeconds":5}),
            headers: vec![("Retry-After", "24")],
        },
    ]);
    let error = api.submit(&report, || false).unwrap_err();
    assert_eq!(
        (error.error, error.retry_after_seconds),
        ("report_pending", 24)
    );
    assert_eq!(requests.join().unwrap().len(), 2);
}

#[test]
fn checks_success_receipt_and_handles_a_lost_connection() {
    let report = Report::prepare(draft(), None).unwrap();
    let expiry = Utc::now() + chrono::TimeDelta::minutes(1);
    for id in [report.report_id, Uuid::new_v4()] {
        let (api, requests) = serve(vec![
            Reply::challenge("token", expiry),
            Reply::new(201, json!({"ok":true,"reportId":id})),
        ]);
        let expected = if id == report.report_id {
            Ok(Status::Submitted)
        } else {
            Err(network_error())
        };
        assert_eq!(api.submit(&report, || false), expected);
        requests.join().unwrap();
    }
    let api = Intake::new("http://127.0.0.1:0").unwrap();
    assert_eq!(api.submit(&report, || false), Err(network_error()));
    assert_eq!(api.submit(&report, || true), Ok(Status::Cancelled));
}

#[test]
fn maps_worker_errors_and_honors_retry_after() {
    let cases = [
        (400, "invalid_report", None, None, 0),
        (400, "invalid_json", None, None, 0),
        (409, "report_pending", Some(8), None, 8),
        (409, "report_id_conflict", None, None, 0),
        (413, "body_too_large", None, None, 0),
        (415, "unsupported_media_type", None, None, 0),
        (429, "rate_limited", Some(41), Some(10), 41),
        (429, "duplicate_report", None, None, 0),
        (429, "duplicate_report", Some(41), None, 41),
        (502, "delivery_failed", None, Some(2), 30),
        (502, "delivery_failed", Some(44), None, 44),
        (503, "service_unavailable", None, Some(11), 11),
    ];
    for (status, error, header, json_wait, seconds) in cases {
        let receipt = Receipt {
            error: Some(error.into()),
            retry_after_seconds: json_wait,
            ..Receipt::default()
        };
        let result = failure(status, header, &receipt);
        assert_eq!((result.error, result.retry_after_seconds), (error, seconds));
        let shared = match error {
            "rate_limited" | "report_pending" | "delivery_failed" | "service_unavailable" => {
                Some((error, seconds))
            }
            _ => None,
        };
        assert_eq!(result.shared_retry_delay(), shared);
    }
    for status in [403, 404, 405, 500] {
        let result = failure(status, Some(41), &Receipt::default());
        assert_eq!(result.error, "unexpected_response");
        assert_eq!(result.shared_retry_delay(), None);
    }
    let now = SystemTime::UNIX_EPOCH + Duration::from_secs(60);
    assert_eq!(parse_retry_after("19", now), Some(19));
    assert_eq!(
        parse_retry_after("Thu, 01 Jan 1970 00:01:35 GMT", now),
        Some(35)
    );
    assert_eq!(
        parse_retry_after("Thu, 01 Jan 1970 00:00:12 GMT", now),
        Some(0)
    );
    assert_eq!(parse_retry_after("garbage", now), None);
}
