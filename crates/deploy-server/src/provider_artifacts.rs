use super::*;
use deploy_core::artifact::MAX_ARTIFACT_FILE_BYTES;
use quick_xml::{events::Event, Reader};
use std::collections::BTreeSet;

const MAX_LIST_PAGES: usize = 1000;
const MAX_LIST_XML_BYTES: usize = 4 * 1024 * 1024;

#[derive(clap::Args, Default)]
#[group(id = "artifact_provider")]
pub struct ArtifactConfiguration {
    #[arg(long)]
    pub artifact_provider_endpoint: Option<String>,
    #[arg(long)]
    pub artifact_provider_bucket: Option<String>,
    #[arg(long)]
    pub artifact_provider_region: Option<String>,
    #[arg(long)]
    pub artifact_provider_ca_file: Option<PathBuf>,
}

#[derive(Debug, Eq, PartialEq)]
pub enum ConditionalPut {
    Created,
    PreconditionFailed,
}

fn forbidden() -> Error {
    Error::new(
        StatusCode::BAD_GATEWAY,
        "provider_forbidden",
        "transfer",
        "Object storage rejected the request",
    )
}

impl Provider {
    pub fn from_artifact_configuration(
        config: ArtifactConfiguration,
    ) -> std::result::Result<Option<Self>, Box<dyn std::error::Error>> {
        Self::from_artifact_environment(config, |name| std::env::var(name))
    }

    pub(crate) fn from_artifact_environment(
        config: ArtifactConfiguration,
        environment: impl Fn(&str) -> std::result::Result<String, std::env::VarError>,
    ) -> std::result::Result<Option<Self>, Box<dyn std::error::Error>> {
        let any_set = config.artifact_provider_endpoint.is_some()
            || config.artifact_provider_bucket.is_some()
            || config.artifact_provider_region.is_some()
            || config.artifact_provider_ca_file.is_some();
        if !any_set {
            return Ok(None);
        }
        let endpoint = config
            .artifact_provider_endpoint
            .ok_or("artifact provider requires --artifact-provider-endpoint")?;
        let bucket = config
            .artifact_provider_bucket
            .ok_or("artifact provider requires --artifact-provider-bucket")?;
        let region = config
            .artifact_provider_region
            .ok_or("artifact provider requires --artifact-provider-region")?;
        let provider = Self::configure_with_env_names(
            Configuration {
                provider_endpoint: endpoint,
                provider_bucket: bucket,
                provider_region: region,
                provider_ca_file: config.artifact_provider_ca_file,
            },
            "TAKEOFF_ARTIFACT_PROVIDER_ACCESS_KEY",
            "TAKEOFF_ARTIFACT_PROVIDER_SECRET_KEY",
            environment,
        )
        .map_err(|_| "invalid or unavailable artifact provider configuration")?;
        Ok(Some(provider))
    }

    fn object_url(&self, key: &str, query: &[(&str, &str)]) -> Result<Url> {
        if key.is_empty()
            || key.starts_with('/')
            || key.split('/').any(|p| p == "." || p == "..")
            || key.chars().any(char::is_control)
        {
            return Err(integrity());
        }
        let mut url = self.endpoint.clone();
        url.set_path(&format!(
            "/{}/{}",
            encode(&self.bucket, false),
            encode(key, true)
        ));
        apply_query(&mut url, query);
        Ok(url)
    }

    fn bucket_url(&self, query: &[(&str, &str)]) -> Url {
        let mut url = self.endpoint.clone();
        url.set_path(&format!("/{}", encode(&self.bucket, false)));
        apply_query(&mut url, query);
        url
    }

    async fn send_url(
        &self,
        method: Method,
        url: Url,
        mut headers: HeaderMap,
        payload: &str,
        body: Body,
    ) -> Result<Response> {
        self.signing
            .sign(&method, &url, &mut headers, payload)
            .map_err(|_| unavailable())?;
        self.client
            .request(method, url)
            .headers(headers)
            .body(body)
            .send()
            .await
            .map_err(|_| unavailable())
    }

    pub async fn put_if_none_match(
        &self,
        key: &str,
        content_type: &str,
        cache_control: Option<&str>,
        sha256: &str,
        bytes: Vec<u8>,
    ) -> Result<ConditionalPut> {
        if bytes.len() as u64 > MAX_ARTIFACT_FILE_BYTES {
            return Err(integrity());
        }
        let payload = hash(&bytes);
        if payload != sha256 {
            return Err(integrity());
        }
        let checksum_b64 = checksum(sha256).ok_or_else(integrity)?;
        let mut headers = HeaderMap::new();
        header(&mut headers, "if-none-match", "*")?;
        header(&mut headers, "content-type", content_type)?;
        header(&mut headers, "content-length", &bytes.len().to_string())?;
        header(&mut headers, "x-amz-checksum-sha256", &checksum_b64)?;
        if let Some(cc) = cache_control {
            header(&mut headers, "cache-control", cc)?;
        }
        let url = self.object_url(key, &[])?;
        let response = self
            .send_url(Method::PUT, url, headers, &payload, Body::from(bytes))
            .await?;
        match response.status() {
            StatusCode::OK => Ok(ConditionalPut::Created),
            StatusCode::PRECONDITION_FAILED => Ok(ConditionalPut::PreconditionFailed),
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => Err(forbidden()),
            _ => Err(unavailable()),
        }
    }

    pub async fn list_prefix(&self, prefix: &str) -> Result<Vec<String>> {
        if prefix.is_empty()
            || prefix.starts_with('/')
            || prefix.split('/').any(|p| p == "." || p == "..")
            || prefix.chars().any(char::is_control)
        {
            return Err(integrity());
        }
        let empty_payload = hash(b"");
        let mut keys = Vec::new();
        let mut seen_keys = BTreeSet::new();
        let mut seen_tokens = BTreeSet::new();
        let mut continuation: Option<String> = None;

        for _ in 0..MAX_LIST_PAGES {
            let mut query: Vec<(&str, &str)> = vec![("list-type", "2"), ("prefix", prefix)];
            if let Some(token) = continuation.as_deref() {
                query.push(("continuation-token", token));
            }
            let url = self.bucket_url(&query);
            let mut response = self
                .send_url(
                    Method::GET,
                    url,
                    HeaderMap::new(),
                    &empty_payload,
                    Body::from(""),
                )
                .await?;
            match response.status() {
                StatusCode::OK => {}
                StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => return Err(forbidden()),
                _ => return Err(unavailable()),
            }
            let mut body = Vec::new();
            while let Some(chunk) = response.chunk().await.map_err(|_| unavailable())? {
                if chunk.len() > MAX_LIST_XML_BYTES.saturating_sub(body.len()) {
                    return Err(unavailable());
                }
                body.extend_from_slice(&chunk);
            }
            let page = parse_list_v2_xml(&body).map_err(|_| unavailable())?;
            for key in page.keys {
                if !key.starts_with(prefix) || !seen_keys.insert(key.clone()) {
                    return Err(integrity());
                }
                keys.push(key);
            }
            if !page.is_truncated {
                if page.next_token.is_some() {
                    return Err(unavailable());
                }
                keys.sort();
                return Ok(keys);
            }
            let Some(next) = page.next_token.filter(|t| !t.is_empty()) else {
                return Err(unavailable());
            };
            if !seen_tokens.insert(next.clone()) {
                return Err(unavailable());
            }
            continuation = Some(next);
        }
        Err(unavailable())
    }

    pub async fn get_bytes(&self, key: &str, max_bytes: u64) -> Result<Option<Vec<u8>>> {
        let url = self.object_url(key, &[])?;
        let mut response = self
            .send_url(
                Method::GET,
                url,
                HeaderMap::new(),
                &hash(b""),
                Body::from(""),
            )
            .await?;
        match response.status() {
            StatusCode::NOT_FOUND => return Ok(None),
            StatusCode::OK => {}
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => return Err(forbidden()),
            _ => return Err(unavailable()),
        }
        let declared_length = response.content_length();
        if declared_length.is_some_and(|len| len > max_bytes) {
            return Err(integrity());
        }
        let mut out = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|_| unavailable())? {
            if (out.len() as u64).saturating_add(chunk.len() as u64) > max_bytes {
                return Err(integrity());
            }
            out.extend_from_slice(&chunk);
        }
        if declared_length.is_some_and(|len| out.len() as u64 != len) {
            return Err(integrity());
        }
        Ok(Some(out))
    }
}

fn apply_query(url: &mut Url, query: &[(&str, &str)]) {
    if !query.is_empty() {
        let mut pairs = query
            .iter()
            .map(|(key, value)| (encode(key, false), encode(value, false)))
            .collect::<Vec<_>>();
        pairs.sort();
        url.set_query(Some(
            &pairs
                .into_iter()
                .map(|(key, value)| format!("{key}={value}"))
                .collect::<Vec<_>>()
                .join("&"),
        ));
    }
}

struct ListPage {
    keys: Vec<String>,
    is_truncated: bool,
    next_token: Option<String>,
}

fn parse_list_v2_xml(bytes: &[u8]) -> std::result::Result<ListPage, ()> {
    let mut reader = Reader::from_reader(bytes);
    let mut stack: Vec<String> = Vec::new();
    let mut seen_root = false;
    let mut keys = Vec::new();
    let mut is_truncated: Option<bool> = None;
    let mut next_token: Option<String> = None;
    let mut capture: Option<String> = None;

    loop {
        match reader.read_event().map_err(|_| ())? {
            Event::Start(tag) => {
                for attr in tag.attributes() {
                    attr.map_err(|_| ())?;
                }
                let name = std::str::from_utf8(tag.local_name().as_ref())
                    .map_err(|_| ())?
                    .to_owned();
                if stack.is_empty() {
                    if seen_root || name != "ListBucketResult" {
                        return Err(());
                    }
                    seen_root = true;
                }
                stack.push(name);
                if matches_path(&stack, &["ListBucketResult", "IsTruncated"])
                    || matches_path(&stack, &["ListBucketResult", "NextContinuationToken"])
                    || matches_path(&stack, &["ListBucketResult", "Contents", "Key"])
                {
                    capture = Some(String::new());
                }
            }
            Event::Empty(tag) => {
                for attr in tag.attributes() {
                    attr.map_err(|_| ())?;
                }
                let local_name = tag.local_name();
                let name = std::str::from_utf8(local_name.as_ref())
                    .map_err(|_| ())?;
                if stack.len() == 1 && stack[0] == "ListBucketResult" {
                    if name == "IsTruncated" {
                        return Err(());
                    }
                    if name == "NextContinuationToken" {
                        if next_token.replace(String::new()).is_some() {
                            return Err(());
                        }
                    }
                } else if stack.len() == 2
                    && stack[0] == "ListBucketResult"
                    && stack[1] == "Contents"
                    && name == "Key"
                {
                    return Err(());
                }
            }
            Event::Text(text) => {
                if let Some(buf) = capture.as_mut() {
                    buf.push_str(&text.decode().map_err(|_| ())?);
                }
            }
            Event::CData(text) => {
                if let Some(buf) = capture.as_mut() {
                    buf.push_str(&text.decode().map_err(|_| ())?);
                }
            }
            Event::GeneralRef(reference) => {
                if let Some(buf) = capture.as_mut() {
                    if let Some(ch) = reference.resolve_char_ref().map_err(|_| ())? {
                        buf.push(ch);
                    } else {
                        buf.push(match reference.as_ref() {
                            b"amp" => '&',
                            b"lt" => '<',
                            b"gt" => '>',
                            b"quot" => '"',
                            b"apos" => '\'',
                            _ => return Err(()),
                        });
                    }
                } else if reference.resolve_char_ref().map_err(|_| ())?.is_none()
                    && !matches!(
                        reference.as_ref(),
                        b"amp" | b"lt" | b"gt" | b"quot" | b"apos"
                    )
                {
                    return Err(());
                }
            }
            Event::End(_) => {
                if matches_path(&stack, &["ListBucketResult", "IsTruncated"]) {
                    let value = capture.take().ok_or(())?;
                    let parsed = match value.as_str() {
                        "true" => true,
                        "false" => false,
                        _ => return Err(()),
                    };
                    if is_truncated.replace(parsed).is_some() {
                        return Err(());
                    }
                } else if matches_path(&stack, &["ListBucketResult", "NextContinuationToken"]) {
                    let value = capture.take().ok_or(())?;
                    if next_token.replace(value).is_some() {
                        return Err(());
                    }
                } else if matches_path(&stack, &["ListBucketResult", "Contents", "Key"]) {
                    let value = capture.take().ok_or(())?;
                    if value.is_empty() {
                        return Err(());
                    }
                    keys.push(value);
                }
                stack.pop().ok_or(())?;
            }
            Event::Decl(_) | Event::Comment(_) => {}
            Event::Eof => break,
            _ => return Err(()),
        }
    }
    if !seen_root || !stack.is_empty() {
        return Err(());
    }
    Ok(ListPage {
        keys,
        is_truncated: is_truncated.unwrap_or(false),
        next_token,
    })
}

fn matches_path(stack: &[String], expected: &[&str]) -> bool {
    stack.len() == expected.len() && stack.iter().zip(expected).all(|(a, b)| a == b)
}

#[cfg(test)]
mod artifact_provider_tests {
    use super::*;
    use axum::{
        body::{to_bytes, Body as AxumBody},
        extract::{Request, State},
        response::Response as AxumResponse,
        Router,
    };
    use deploy_core::artifact::IMMUTABLE_CACHE_CONTROL;
    use std::collections::BTreeMap;
    use std::sync::{Arc, Mutex};

    const R2_ACCESS: &str = "SYNTHETIC_R2_ACCESS";
    const R2_SECRET: &str = "synthetic-r2-secret-never-spaces";

    #[derive(Clone)]
    struct StoredObject {
        bytes: Vec<u8>,
        content_type: String,
        cache_control: Option<String>,
    }

    #[derive(Default)]
    struct R2State {
        objects: BTreeMap<String, StoredObject>,
        page_size: usize,
        repeat_token: bool,
        redirect_reads: bool,
        fail_reads: bool,
        put_count: usize,
    }

    fn resp(status: u16, headers: &[(&str, &str)], body: impl Into<AxumBody>) -> AxumResponse {
        let mut b = AxumResponse::builder().status(status);
        for (k, v) in headers {
            b = b.header(*k, *v);
        }
        b.body(body.into()).unwrap()
    }

    async fn handle_r2(State(state): State<Arc<Mutex<R2State>>>, req: Request) -> AxumResponse {
        let (parts, body) = req.into_parts();
        let body = to_bytes(body, 2 * 1024 * 1024).await.unwrap();
        let auth = parts.headers["authorization"].to_str().unwrap();
        assert!(auth.starts_with(&format!("AWS4-HMAC-SHA256 Credential={R2_ACCESS}/")));
        assert!(!parts.headers.contains_key("x-amz-acl"));

        let path = parts.uri.path();
        if path == "/r2-bucket" && parts.method == Method::GET {
            let parsed_url = Url::parse(&format!("http://localhost{}", parts.uri)).unwrap();
            let query: BTreeMap<String, String> = parsed_url
                .query_pairs()
                .map(|(k, v)| (k.into_owned(), v.into_owned()))
                .collect();
            assert_eq!(query.get("list-type").map(String::as_str), Some("2"));
            let prefix = query.get("prefix").cloned().unwrap_or_default();
            let guard = state.lock().unwrap();
            let matching: Vec<String> = guard
                .objects
                .keys()
                .filter(|k| k.starts_with(&prefix))
                .cloned()
                .collect();
            let page_size = if guard.page_size == 0 {
                usize::MAX
            } else {
                guard.page_size
            };
            let start: usize = query
                .get("continuation-token")
                .and_then(|t| t.strip_prefix("tok/"))
                .and_then(|n| n.parse().ok())
                .unwrap_or(0);
            let end = (start + page_size).min(matching.len());
            let truncated = end < matching.len();
            let mut xml_out = String::from(r#"<?xml version="1.0" encoding="UTF-8"?><ListBucketResult xmlns="http://s3.amazonaws.com/doc/2006-03-01/">"#);
            xml_out.push_str(&format!("<IsTruncated>{truncated}</IsTruncated>"));
            if truncated {
                let next_tok = if guard.repeat_token && start > 0 {
                    format!("tok/{start}")
                } else {
                    format!("tok/{end}")
                };
                xml_out.push_str(&format!(
                    "<NextContinuationToken>{}</NextContinuationToken>",
                    signing::escape(&next_tok)
                ));
            }
            for k in &matching[start..end] {
                xml_out.push_str(&format!(
                    "<Contents><Key>{}</Key></Contents>",
                    signing::escape(k)
                ));
            }
            xml_out.push_str("</ListBucketResult>");
            return resp(200, &[("content-type", "application/xml")], xml_out);
        }

        let key = path.strip_prefix("/r2-bucket/").unwrap();
        match parts.method {
            Method::PUT => {
                assert_eq!(parts.headers["if-none-match"], "*");
                let expected_sum = checksum(&hash(&body)).unwrap();
                assert_eq!(parts.headers["x-amz-checksum-sha256"], expected_sum);
                let mut guard = state.lock().unwrap();
                guard.put_count += 1;
                if guard.objects.contains_key(key) {
                    return resp(412, &[], "");
                }
                guard.objects.insert(
                    key.to_owned(),
                    StoredObject {
                        bytes: body.to_vec(),
                        content_type: parts.headers["content-type"].to_str().unwrap().to_owned(),
                        cache_control: parts
                            .headers
                            .get("cache-control")
                            .map(|v| v.to_str().unwrap().to_owned()),
                    },
                );
                resp(200, &[], "")
            }
            Method::GET => {
                let guard = state.lock().unwrap();
                if guard.redirect_reads {
                    return resp(302, &[("location", "https://other.invalid/x")], "");
                }
                if guard.fail_reads {
                    return resp(500, &[], "");
                }
                match guard.objects.get(key) {
                    Some(obj) => resp(
                        200,
                        &[("content-type", &obj.content_type)],
                        obj.bytes.clone(),
                    ),
                    None => resp(404, &[], ""),
                }
            }
            _ => resp(405, &[], ""),
        }
    }

    async fn start_r2(state: Arc<Mutex<R2State>>) -> Provider {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = Router::new().fallback(handle_r2).with_state(state);
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Provider::from_artifact_environment(
            ArtifactConfiguration {
                artifact_provider_endpoint: Some(format!("http://{addr}")),
                artifact_provider_bucket: Some("r2-bucket".into()),
                artifact_provider_region: Some("auto".into()),
                artifact_provider_ca_file: None,
            },
            |name| match name {
                "TAKEOFF_ARTIFACT_PROVIDER_ACCESS_KEY" => Ok(R2_ACCESS.into()),
                "TAKEOFF_ARTIFACT_PROVIDER_SECRET_KEY" => Ok(R2_SECRET.into()),
                _ => Err(std::env::VarError::NotPresent),
            },
        )
        .unwrap()
        .unwrap()
    }

    #[tokio::test]
    async fn concurrent_conditional_puts_keep_winner_and_reject_loser() {
        let state = Arc::new(Mutex::new(R2State::default()));
        let provider = Arc::new(start_r2(state.clone()).await);

        let body_a = b"winner-a".to_vec();
        let body_b = b"winner-b".to_vec();
        let key = "pfly-theme/v1.0.1/assets/themes/index.json";

        let p1 = provider.clone();
        let p2 = provider.clone();
        let a_clone = body_a.clone();
        let b_clone = body_b.clone();
        let a_hash = hash(&a_clone);
        let b_hash = hash(&b_clone);
        let (r1, r2) = tokio::join!(
            p1.put_if_none_match(
                key,
                "application/json",
                Some(IMMUTABLE_CACHE_CONTROL),
                &a_hash,
                a_clone
            ),
            p2.put_if_none_match(
                key,
                "application/json",
                Some(IMMUTABLE_CACHE_CONTROL),
                &b_hash,
                b_clone
            ),
        );
        let outcomes = [r1.unwrap(), r2.unwrap()];
        assert!(outcomes.contains(&ConditionalPut::Created));
        assert!(outcomes.contains(&ConditionalPut::PreconditionFailed));

        let stored = provider.get_bytes(key, 1024).await.unwrap().unwrap();
        assert!(stored == body_a || stored == body_b);
        let guard = state.lock().unwrap();
        assert_eq!(
            guard.objects[key].cache_control.as_deref(),
            Some(IMMUTABLE_CACHE_CONTROL)
        );
        assert_eq!(guard.objects[key].content_type, "application/json");
    }

    #[tokio::test]
    async fn paginated_listing_preserves_nested_duplicate_basenames_and_rejects_loops() {
        let state = Arc::new(Mutex::new(R2State {
            page_size: 2,
            ..Default::default()
        }));
        let provider = start_r2(state.clone()).await;

        for (key, mime) in [
            ("pfly-theme/v1.0.1/assets/themes/index.json", "application/json"),
            ("pfly-theme/v1.0.1/assets/other/index.json", "application/json"),
            ("pfly-theme/v1.0.1/assets/pfly.css", "text/css"),
            ("pfly-theme/v1.0.1/theme.tar.gz", "application/gzip"),
        ] {
            let bytes = key.as_bytes().to_vec();
            assert_eq!(
                provider
                    .put_if_none_match(key, mime, Some(IMMUTABLE_CACHE_CONTROL), &hash(&bytes), bytes)
                    .await
                    .unwrap(),
                ConditionalPut::Created
            );
        }

        let listed = provider.list_prefix("pfly-theme/v1.0.1/").await.unwrap();
        assert_eq!(
            listed,
            vec![
                "pfly-theme/v1.0.1/assets/other/index.json",
                "pfly-theme/v1.0.1/assets/pfly.css",
                "pfly-theme/v1.0.1/assets/themes/index.json",
                "pfly-theme/v1.0.1/theme.tar.gz",
            ]
        );

        // Repeated continuation token is rejected.
        {
            let mut guard = state.lock().unwrap();
            guard.page_size = 1;
            guard.repeat_token = true;
        }
        assert!(provider.list_prefix("pfly-theme/v1.0.1/").await.is_err());

        // Redirects and read failures are rejected.
        state.lock().unwrap().redirect_reads = true;
        assert!(provider
            .get_bytes("pfly-theme/v1.0.1/assets/pfly.css", 1024)
            .await
            .is_err());
        state.lock().unwrap().redirect_reads = false;
        state.lock().unwrap().fail_reads = true;
        assert!(provider
            .get_bytes("pfly-theme/v1.0.1/assets/pfly.css", 1024)
            .await
            .is_err());
    }

    #[test]
    fn artifact_configuration_requires_complete_settings_and_separate_credentials() {
        assert!(Provider::from_artifact_environment(
            ArtifactConfiguration::default(),
            |_| Err(std::env::VarError::NotPresent),
        )
        .unwrap()
        .is_none());

        // Spaces credentials alone must not configure the R2 provider.
        assert!(Provider::from_artifact_environment(
            ArtifactConfiguration {
                artifact_provider_endpoint: Some("http://127.0.0.1:9".into()),
                artifact_provider_bucket: Some("r2-bucket".into()),
                artifact_provider_region: Some("auto".into()),
                artifact_provider_ca_file: None,
            },
            test_environment,
        )
        .is_err());
    }
}
