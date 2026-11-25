//! Coarse RFC 9110 Server-Timing emission and strict Dash metric forwarding.
use axum::{
    extract::Request,
    http::{HeaderName, HeaderValue},
    middleware::Next,
    response::Response,
};
use std::{
    cell::RefCell,
    time::{Duration, Instant},
};

const MAX_FORWARDED_METRICS: usize = 32;
const MAX_HEADER_BYTES: usize = 8192;
const MAX_DURATION_MS: f64 = 86_400_000.0;

pub struct ServerTiming {
    started: Instant,
    authenticated: bool,
    entries: Vec<(String, f64)>,
}

impl ServerTiming {
    pub fn new() -> Self {
        Self {
            started: Instant::now(),
            authenticated: false,
            entries: Vec::new(),
        }
    }

    pub fn record(&mut self, name: &str, duration: Duration) {
        if !valid_token(name) {
            return;
        }
        let ms = duration.as_secs_f64() * 1000.0;
        if !ms.is_finite() || ms < 0.0 {
            return;
        }
        if let Some((_, existing)) = self.entries.iter_mut().find(|(k, _)| k == name) {
            *existing += ms;
        } else {
            self.entries.push((name.to_owned(), ms));
        }
    }

    pub fn extend_dash(&mut self, headers: &[String]) {
        let mut added = 0usize;
        for raw in headers {
            if added >= MAX_FORWARDED_METRICS {
                break;
            }
            for (name, ms) in parse_server_timing(raw, MAX_FORWARDED_METRICS - added) {
                let prefixed = format!("dash_{name}");
                if let Some((_, existing)) = self.entries.iter_mut().find(|(k, _)| k == &prefixed) {
                    *existing += ms;
                } else {
                    self.entries.push((prefixed, ms));
                    added += 1;
                }
            }
        }
    }

    pub fn header_value(&self) -> HeaderValue {
        let mut parts = Vec::with_capacity(self.entries.len() + 1);
        for (name, ms) in &self.entries {
            parts.push(format!("{name};dur={ms:.1}"));
        }
        let total_ms = (self.started.elapsed().as_secs_f64() * 1000.0).max(0.0);
        parts.push(format!("total;dur={total_ms:.1}"));
        HeaderValue::from_str(&parts.join(", "))
            .expect("validated ASCII tokens and finite decimals form a valid HeaderValue")
    }

    fn attach(self, response: &mut Response) {
        response
            .headers_mut()
            .insert(HeaderName::from_static("server-timing"), self.header_value());
    }
}

tokio::task_local! {
    static REQUEST_TIMING: RefCell<Option<ServerTiming>>;
}

pub(crate) async fn trace(request: Request, next: Next) -> Response {
    REQUEST_TIMING
        .scope(RefCell::new(Some(ServerTiming::new())), async {
            let mut response = next.run(request).await;
            REQUEST_TIMING.with(|timing| {
                if let Some(timing) = timing.take().filter(|timing| timing.authenticated) {
                    timing.attach(&mut response);
                }
            });
            response
        })
        .await
}

fn update(f: impl FnOnce(&mut ServerTiming)) {
    let _ = REQUEST_TIMING.try_with(|timing| {
        if let Some(timing) = timing.borrow_mut().as_mut() {
            f(timing);
        }
    });
}

pub(crate) fn authenticated() {
    update(|timing| timing.authenticated = true);
}

pub(crate) fn record(name: &str, elapsed: Duration) {
    update(|timing| timing.record(name, elapsed));
}

pub(crate) fn merge(worker: ServerTiming) {
    update(|timing| {
        for (name, ms) in worker.entries {
            if let Some((_, existing)) = timing.entries.iter_mut().find(|(key, _)| *key == name) {
                *existing += ms;
            } else {
                timing.entries.push((name, ms));
            }
        }
    });
}

fn valid_token(token: &str) -> bool {
    !token.is_empty()
        && token.len() <= 48
        && token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn parse_duration_ms(raw: &str) -> Option<f64> {
    if raw.is_empty() || raw.len() > 24 {
        return None;
    }
    let mut dots = 0usize;
    let mut digits = 0usize;
    for byte in raw.bytes() {
        if byte.is_ascii_digit() {
            digits += 1;
        } else if byte == b'.' {
            dots += 1;
            if dots > 1 {
                return None;
            }
        } else {
            return None;
        }
    }
    if digits == 0 {
        return None;
    }
    let value: f64 = raw.parse().ok()?;
    if value.is_finite() && (0.0..=MAX_DURATION_MS).contains(&value) {
        Some(value)
    } else {
        None
    }
}

pub(crate) fn parse_server_timing(raw: &str, limit: usize) -> Vec<(String, f64)> {
    if raw.len() > MAX_HEADER_BYTES || limit == 0 {
        return Vec::new();
    }
    let mut out = Vec::new();
    for segment in raw.split(',') {
        if out.len() >= limit {
            break;
        }
        let mut parts = segment.split(';');
        let Some(name) = parts.next().map(str::trim) else {
            continue;
        };
        if !valid_token(name) {
            continue;
        }
        let mut duration: Option<f64> = None;
        let mut invalid = false;
        for param in parts {
            let param = param.trim();
            if param.is_empty() {
                continue;
            }
            let Some((key, value)) = param.split_once('=') else {
                continue;
            };
            if key.trim().eq_ignore_ascii_case("dur") {
                if duration.is_some() {
                    invalid = true;
                    break;
                }
                match parse_duration_ms(value.trim()) {
                    Some(ms) => duration = Some(ms),
                    None => {
                        invalid = true;
                        break;
                    }
                }
            }
        }
        if !invalid {
            if let Some(ms) = duration {
                out.push((name.to_owned(), ms));
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_and_sanitizes_dash_server_timing_strictly() {
        let header = concat!(
            "auth;dur=12.3, ",
            "caddy_validate;dur=456.7;desc=\"/etc/secret/path\", ",
            "../escape;dur=1.0, ",
            "neg;dur=-2.0, ",
            "nan;dur=NaN, ",
            "inf;dur=inf, ",
            "sci;dur=1e5, ",
            "dup;dur=1.0;dur=2.0, ",
            "no_dur;desc=\"hello\", ",
            "too_long_metric_name_exceeding_forty_eight_characters_limit;dur=1.0, ",
            "total;dur=500.0"
        );
        let parsed = parse_server_timing(header, MAX_FORWARDED_METRICS);
        assert_eq!(
            parsed,
            vec![
                ("auth".to_owned(), 12.3),
                ("caddy_validate".to_owned(), 456.7),
                ("total".to_owned(), 500.0),
            ]
        );
    }

    #[test]
    fn bounds_forwarded_metric_count_and_oversized_headers() {
        let many = (0..50)
            .map(|i| format!("m{i};dur={i}.0"))
            .collect::<Vec<_>>()
            .join(", ");
        let mut timing = ServerTiming::new();
        timing.extend_dash(&[many]);
        let value = timing.header_value();
        let text = value.to_str().unwrap();
        // 32 forwarded dash_* entries + 1 total entry
        assert_eq!(text.split(',').count(), 33);
        assert!(text.contains("dash_m0;dur=0.0"));
        assert!(text.contains("dash_m31;dur=31.0"));
        assert!(!text.contains("dash_m32"));
        assert!(text.contains("total;dur="));

        let huge = "a;dur=1.0, ".repeat(1000);
        assert!(parse_server_timing(&huge, MAX_FORWARDED_METRICS).is_empty());
    }
}
