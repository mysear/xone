use crate::history_queue::{
    HistoryArchiveManifest, HistoryArchivePage, HistoryArchivePin, HistoryArchiveReceipt,
};
use sha2::{Digest, Sha256};
use std::time::Duration;
use xone_domain::{err, Result};
pub(super) use xone_kafka_transport::checkpoint::RemotePublication;
use xone_kafka_transport::checkpoint::{self, Manifest};
pub struct Remote {
    base: String,
    token: String,
    client: reqwest::Client,
}
impl Remote {
    pub fn new(
        store: &xone_config::CheckpointStore,
        token: &str,
        timeout: Duration,
    ) -> Result<Self> {
        store.validate()?;
        if timeout.is_zero()
            || timeout > Duration::from_secs(60)
            || token.len() > 8192
            || !token.bytes().all(|b| (0x21..=0x7e).contains(&b))
        {
            return Err(err("CHECKPOINT_REMOTE_CONFIG"));
        }
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(timeout)
            .build()
            .map_err(|_| err("CHECKPOINT_REMOTE_CLIENT"))?;
        Ok(Self {
            base: store.base_url.clone(),
            token: token.into(),
            client,
        })
    }
    fn request(&self, method: reqwest::Method, url: &str) -> reqwest::RequestBuilder {
        let request = self.client.request(method, url);
        if self.token.is_empty() {
            request
        } else {
            request.bearer_auth(&self.token)
        }
    }
    pub fn manifest_url(&self, m: &Manifest) -> String {
        format!("{}/public-v2/{}/manifest.json", self.base, m.sha256)
    }
    pub fn candidate_name(&self) -> String {
        format!(
            "candidate-{}.json",
            hex::encode(Sha256::digest(self.base.as_bytes()))
        )
    }
    pub fn marker_name(&self) -> String {
        format!(
            "remote-{}.json",
            hex::encode(Sha256::digest(self.base.as_bytes()))
        )
    }
    async fn get_bounded(&self, url: &str, maximum: usize) -> Result<Option<reqwest::Response>> {
        let response = self
            .request(reqwest::Method::GET, url)
            .send()
            .await
            .map_err(|_| err("CHECKPOINT_REMOTE_NETWORK"))?;
        if response.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if response.status() != reqwest::StatusCode::OK
            || response.headers().contains_key("content-encoding")
            || response
                .content_length()
                .is_some_and(|n| n > maximum as u64)
        {
            return Err(err("CHECKPOINT_REMOTE_STATUS_OR_LIMIT"));
        }
        Ok(Some(response))
    }

    pub(crate) async fn get(&self, url: &str, maximum: usize) -> Result<Option<Vec<u8>>> {
        let Some(mut response) = self.get_bounded(url, maximum).await? else {
            return Ok(None);
        };
        let mut raw = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|_| err("CHECKPOINT_REMOTE_NETWORK"))?
        {
            if raw.len().saturating_add(chunk.len()) > maximum {
                return Err(err("CHECKPOINT_REMOTE_READ_LIMIT"));
            }
            raw.extend_from_slice(&chunk);
        }
        Ok(Some(raw))
    }

    async fn matches_remote(&self, url: &str, expected: &[u8]) -> Result<Option<bool>> {
        let Some(mut response) = self.get_bounded(url, expected.len()).await? else {
            return Ok(None);
        };
        let mut received = 0usize;
        let mut matches = true;
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|_| err("CHECKPOINT_REMOTE_NETWORK"))?
        {
            let end = received.saturating_add(chunk.len());
            let expected_chunk = expected
                .get(received..end)
                .ok_or_else(|| err("CHECKPOINT_REMOTE_READ_LIMIT"))?;
            matches &= expected_chunk == chunk.as_ref();
            received = end;
        }
        Ok(Some(matches && received == expected.len()))
    }

    async fn put(&self, url: &str, raw: &[u8]) -> Result<()> {
        self.put_with_body(url, raw, || raw.to_vec().into()).await
    }

    async fn put_with_body(
        &self,
        url: &str,
        raw: &[u8],
        body: impl FnOnce() -> reqwest::Body,
    ) -> Result<()> {
        if let Some(matches) = self.matches_remote(url, raw).await? {
            return if matches {
                Ok(())
            } else {
                Err(err("CHECKPOINT_REMOTE_CONFLICT"))
            };
        }
        self.create_with_readback(url, raw, body).await
    }

    async fn create_with_readback(
        &self,
        url: &str,
        raw: &[u8],
        body: impl FnOnce() -> reqwest::Body,
    ) -> Result<()> {
        let response = self
            .request(reqwest::Method::PUT, url)
            .header("If-None-Match", "*")
            .header("content-type", "application/octet-stream")
            .body(body())
            .send()
            .await
            .map_err(|_| err("CHECKPOINT_REMOTE_NETWORK"))?;
        let status = response.status();
        drop(response);
        if ![
            reqwest::StatusCode::OK,
            reqwest::StatusCode::CREATED,
            reqwest::StatusCode::NO_CONTENT,
            reqwest::StatusCode::PRECONDITION_FAILED,
            reqwest::StatusCode::CONFLICT,
        ]
        .contains(&status)
        {
            return Err(err("CHECKPOINT_REMOTE_PUT_STATUS"));
        }
        if self.matches_remote(url, raw).await? != Some(true) {
            return Err(err("CHECKPOINT_REMOTE_READBACK"));
        }
        Ok(())
    }
    pub async fn payload(
        &self,
        manifest: &[u8],
        payload: &[u8],
        pin: &str,
        max: usize,
    ) -> Result<Manifest> {
        let m = checkpoint::parse_manifest(manifest, pin, max)?;
        checkpoint::decode(manifest, payload, pin, max)?;
        let mut offset = 0;
        for part in m.parts()? {
            let end = offset + part.size;
            self.put(
                &format!("{}/public-v2/{}/{}", self.base, m.sha256, part.name),
                &payload[offset..end],
            )
            .await?;
            offset = end;
        }
        Ok(m)
    }

    pub async fn read_payload(&self, m: &Manifest) -> Result<Vec<u8>> {
        let parts = m.parts()?;
        let mut payload = Vec::with_capacity(m.size as usize);
        for part in parts {
            let url = format!("{}/public-v2/{}/{}", self.base, m.sha256, part.name);
            let raw = self.get(&url, part.size).await?
                .ok_or_else(|| err("CHECKPOINT_REMOTE_MISSING"))?;
            if raw.len() != part.size || hex::encode(Sha256::digest(&raw)) != part.sha256 {
                return Err(err("CHECKPOINT_PAYLOAD_CHECKSUM"));
            }
            payload.extend_from_slice(&raw);
        }
        if hex::encode(Sha256::digest(&payload)) != m.sha256 {
            return Err(err("CHECKPOINT_PAYLOAD_CHECKSUM"));
        }
        Ok(payload)
    }
    pub async fn manifest(
        &self,
        m: &Manifest,
        raw: &[u8],
        pin: &str,
        max: usize,
    ) -> Result<RemotePublication> {
        let checked = checkpoint::parse_manifest(raw, pin, max)?;
        if checked.sha256 != m.sha256 {
            return Err(err("CHECKPOINT_REMOTE_OBJECT_ID"));
        }
        let url = self.manifest_url(m);
        self.put(&url, raw).await?;
        Ok(RemotePublication {
            manifest_url: url,
            manifest_sha256: pin.into(),
            manifest: m.clone(),
        })
    }

    pub(crate) async fn archive_history(
        &self,
        page: &HistoryArchivePage,
    ) -> Result<HistoryArchiveReceipt> {
        let raw = serde_json::to_vec(&page.manifest).map_err(|_| err("HISTORY_ENCODING"))?;
        let root = self.history_root(&page.manifest.page_sha256);
        let page_url = format!("{root}/page.json");
        let manifest_url = format!("{root}/manifest.json");
        let (stored_page, stored_manifest) = tokio::try_join!(
            self.matches_remote(&page_url, &page.payload),
            self.matches_remote(&manifest_url, &raw),
        )?;
        if stored_page == Some(false) || stored_manifest == Some(false) {
            return Err(err("CHECKPOINT_REMOTE_CONFLICT"));
        }
        if stored_page.is_none() {
            self.create_with_readback(&page_url, &page.payload, || page.payload.clone().into())
                .await?;
        }
        // Publish the manifest only after the exact payload is readable.
        if stored_manifest.is_none() {
            self.create_with_readback(&manifest_url, &raw, || raw.clone().into())
                .await?;
        }
        Ok(HistoryArchiveReceipt {
            manifest: page.manifest.clone(),
            page_url,
            manifest_url,
            manifest_sha256: hex::encode(Sha256::digest(raw)),
        })
    }

    fn history_root(&self, page_sha256: &str) -> String {
        format!("{}/solana-history/v1/{page_sha256}", self.base)
    }

    pub(crate) async fn load_history_manifest(
        &self,
        pin: &HistoryArchivePin,
        maximum: usize,
    ) -> Result<HistoryArchiveReceipt> {
        pin.validate()?;
        let root = self.history_root(&pin.page_sha256);
        let manifest_url = format!("{root}/manifest.json");
        let page_url = format!("{root}/page.json");
        let raw = self
            .get(&manifest_url, 16 << 10)
            .await?
            .ok_or_else(|| err("HISTORY_ARCHIVE_NOT_FOUND"))?;
        if hex::encode(Sha256::digest(&raw)) != pin.manifest_sha256 {
            return Err(err("HISTORY_ARCHIVE_DIGEST"));
        }
        let manifest: HistoryArchiveManifest =
            serde_json::from_slice(&raw).map_err(|_| err("HISTORY_ARCHIVE_MANIFEST"))?;
        if manifest.version != 1
            || manifest.page_sha256 != pin.page_sha256
            || manifest.page_bytes == 0
            || manifest.page_bytes > maximum
            || manifest.from > manifest.to
        {
            return Err(err("HISTORY_ARCHIVE_MANIFEST"));
        }
        Ok(HistoryArchiveReceipt {
            manifest,
            page_url,
            manifest_url,
            manifest_sha256: pin.manifest_sha256.clone(),
        })
    }

    pub(crate) async fn load_history_payload(
        &self,
        receipt: &HistoryArchiveReceipt,
    ) -> Result<Vec<u8>> {
        let url = format!(
            "{}/page.json",
            self.history_root(&receipt.manifest.page_sha256)
        );
        let expected = receipt.manifest.page_bytes;
        let mut response = self
            .get_bounded(&url, expected)
            .await?
            .ok_or_else(|| err("HISTORY_ARCHIVE_NOT_FOUND"))?;
        let mut bytes = Vec::new();
        let mut digest = Sha256::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|_| err("CHECKPOINT_REMOTE_NETWORK"))?
        {
            if bytes.len().saturating_add(chunk.len()) > expected {
                return Err(err("CHECKPOINT_REMOTE_READ_LIMIT"));
            }
            digest.update(&chunk);
            bytes.extend_from_slice(&chunk);
        }
        if bytes.len() != expected || hex::encode(digest.finalize()) != receipt.manifest.page_sha256
        {
            return Err(err("HISTORY_ARCHIVE_DIGEST"));
        }
        Ok(bytes)
    }
}

#[tokio::test]
async fn immutable_readback_checks_chunked_bytes_and_the_exact_bound() {
    use axum::{
        body::Body, extract::Path, http::StatusCode, response::Response, routing::get, Router,
    };
    use bytes::Bytes;
    use std::convert::Infallible;

    let app = Router::new().route(
        "/{kind}",
        get(|Path(kind): Path<String>| async move {
            let tail: &'static [u8] = match kind.as_str() {
                "match" => b"cdef",
                "changed" => b"cxef",
                "short" => b"cde",
                "long" => b"cdefg",
                _ => {
                    return Response::builder()
                        .status(StatusCode::NOT_FOUND)
                        .body(Body::empty())
                        .unwrap()
                }
            };
            let chunks = futures_util::stream::iter([
                Ok::<_, Infallible>(Bytes::from_static(b"ab")),
                Ok(Bytes::from_static(tail)),
            ]);
            Response::new(Body::from_stream(chunks))
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let remote = Remote {
        base: base.clone(),
        token: String::new(),
        client: reqwest::Client::new(),
    };
    for (kind, matched) in [
        ("match", Some(true)),
        ("changed", Some(false)),
        ("short", Some(false)),
        ("missing", None),
    ] {
        assert_eq!(
            remote
                .matches_remote(&format!("{base}/{kind}"), b"abcdef")
                .await
                .unwrap(),
            matched
        );
    }
    assert_eq!(
        remote
            .matches_remote(&format!("{base}/long"), b"abcdef")
            .await
            .unwrap_err()
            .0,
        "CHECKPOINT_REMOTE_READ_LIMIT"
    );
    server.abort();
}
