use super::*;
use deploy_core::transfer::PART_BYTES;
use signing::{escape, etag};
use std::fs::File;
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio_util::io::ReaderStream;
impl Provider {
    fn metadata(blob: &CdnBlob) -> Result<HeaderMap> {
        checksum(&blob.sha256).ok_or_else(integrity)?;
        let mut headers = HeaderMap::new();
        header(&mut headers, "content-type", &blob.content_type)?;
        header(&mut headers, "x-amz-meta-sha256", &blob.sha256)?;
        Ok(headers)
    }
    async fn xml_response(
        mut response: Response,
        root: &str,
    ) -> Result<std::collections::BTreeMap<String, String>> {
        if !response.status().is_success() {
            return Err(unavailable());
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|_| unavailable())? {
            if chunk.len() > 65536usize.saturating_sub(bytes.len()) {
                return Err(unavailable());
            }
            bytes.extend_from_slice(&chunk);
        }
        xml(&bytes, root).map_err(|_| unavailable())
    }
    async fn file_body(file: File, size: u64, digest: &str) -> Result<Body> {
        checksum(digest).ok_or_else(integrity)?;
        let metadata = file.metadata().map_err(|_| integrity())?;
        if !metadata.is_file() || metadata.len() != size {
            return Err(integrity());
        }
        let mut file = tokio::fs::File::from_std(file);
        file.rewind().await.map_err(|_| integrity())?;
        let mut state = Sha256::new();
        let mut buffer = [0u8; 65536];
        let mut remaining = size;
        while remaining != 0 {
            let limit = remaining.min(buffer.len() as u64) as usize;
            let count = file
                .read(&mut buffer[..limit])
                .await
                .map_err(|_| integrity())?;
            if count == 0 {
                return Err(integrity());
            }
            state.update(&buffer[..count]);
            remaining -= count as u64;
        }
        if hex(&state.finalize()) != digest {
            return Err(integrity());
        }
        file.rewind().await.map_err(|_| integrity())?;
        Ok(Body::wrap_stream(ReaderStream::with_capacity(
            file.take(size),
            65536,
        )))
    }
    pub async fn put(&self, blob: &CdnBlob, file: File) -> Result<()> {
        let body = Self::file_body(file, blob.size, &blob.sha256).await?;
        let mut headers = Self::metadata(blob)?;
        let expected = checksum(&blob.sha256).ok_or_else(integrity)?;
        header(&mut headers, "content-length", &blob.size.to_string())?;
        header(&mut headers, "x-amz-checksum-sha256", &expected)?;
        let response = self
            .send(Method::PUT, blob, &[], headers, &blob.sha256, body)
            .await?;
        if !response.status().is_success() {
            return Err(unavailable());
        }
        if !matches(response.headers(), "x-amz-checksum-sha256", &expected) {
            return Err(integrity());
        }
        Ok(())
    }
    pub async fn initiate(&self, blob: &CdnBlob) -> Result<String> {
        let mut headers = Self::metadata(blob)?;
        header(&mut headers, "x-amz-checksum-algorithm", "SHA256")?;
        let response = self
            .send(
                Method::POST,
                blob,
                &[("uploads", "")],
                headers,
                &hash(b""),
                Body::from(""),
            )
            .await?;
        let result = Self::xml_response(response, "InitiateMultipartUploadResult").await?;
        if result.get("Key").is_some_and(|key| key != &blob.key)
            || result
                .get("Bucket")
                .is_some_and(|bucket| bucket != &self.bucket)
        {
            return Err(integrity());
        }
        let id = result
            .get("UploadId")
            .filter(|id| !id.is_empty() && id.len() <= 1024 && !id.chars().any(char::is_control))
            .ok_or_else(unavailable)?;
        Ok(id.clone())
    }
    pub async fn part(
        &self,
        blob: &CdnBlob,
        upload_id: &str,
        number: u32,
        file: File,
        size: u64,
        digest: &str,
    ) -> Result<String> {
        Self::upload_id(upload_id)?;
        let index = number.checked_sub(1).ok_or_else(integrity)? as usize;
        let offset = (index as u64)
            .checked_mul(PART_BYTES)
            .ok_or_else(integrity)?;
        if blob.parts_sha256.get(index).map(String::as_str) != Some(digest)
            || offset >= blob.size
            || size != (blob.size - offset).min(PART_BYTES)
        {
            return Err(integrity());
        }
        let body = Self::file_body(file, size, digest).await?;
        let expected = checksum(digest).ok_or_else(integrity)?;
        let mut headers = HeaderMap::new();
        header(&mut headers, "content-length", &size.to_string())?;
        header(&mut headers, "x-amz-checksum-sha256", &expected)?;
        let response = self
            .send(
                Method::PUT,
                blob,
                &[("partNumber", &number.to_string()), ("uploadId", upload_id)],
                headers,
                digest,
                body,
            )
            .await?;
        if !response.status().is_success() {
            return Err(unavailable());
        }
        if !matches(response.headers(), "x-amz-checksum-sha256", &expected) {
            return Err(integrity());
        }
        let value = response
            .headers()
            .get("etag")
            .and_then(|value| value.to_str().ok())
            .filter(|value| etag(value))
            .ok_or_else(integrity)?;
        if response.headers().get_all("etag").iter().count() != 1 {
            return Err(integrity());
        }
        Ok(value.into())
    }
    pub async fn complete(&self, blob: &CdnBlob, id: &str, etags: &[String]) -> Result<()> {
        Self::upload_id(id)?;
        if etags.is_empty()
            || etags.len() != blob.parts_sha256.len()
            || !etags.iter().all(|value| etag(value))
        {
            return Err(integrity());
        }
        let mut document = String::from(
            "<CompleteMultipartUpload xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\">",
        );
        for (index, (value, digest)) in etags.iter().zip(&blob.parts_sha256).enumerate() {
            let checksum = checksum(digest).ok_or_else(integrity)?;
            document.push_str(&format!("<Part><PartNumber>{}</PartNumber><ETag>{}</ETag><ChecksumSHA256>{checksum}</ChecksumSHA256></Part>", index + 1, escape(value)));
        }
        document.push_str("</CompleteMultipartUpload>");
        let mut headers = HeaderMap::new();
        header(&mut headers, "content-type", "application/xml")?;
        let response = self
            .send(
                Method::POST,
                blob,
                &[("uploadId", id)],
                headers,
                &hash(document.as_bytes()),
                Body::from(document),
            )
            .await?;
        let result = Self::xml_response(response, "CompleteMultipartUploadResult").await?;
        if result.get("ETag").is_none_or(|value| !etag(value))
            || result.get("Key").is_some_and(|key| key != &blob.key)
            || result
                .get("Bucket")
                .is_some_and(|bucket| bucket != &self.bucket)
        {
            return Err(integrity());
        }
        Ok(())
    }
    pub async fn abort(&self, blob: &CdnBlob, id: &str) -> Result<()> {
        Self::upload_id(id)?;
        let mut response = self
            .send(
                Method::DELETE,
                blob,
                &[("uploadId", id)],
                HeaderMap::new(),
                &hash(b""),
                Body::from(""),
            )
            .await?;
        if response.status().is_success() {
            return Ok(());
        }
        if response.status() == StatusCode::NOT_FOUND {
            let mut bytes = Vec::new();
            while let Some(chunk) = response.chunk().await.map_err(|_| unavailable())? {
                if chunk.len() > 65536usize.saturating_sub(bytes.len()) {
                    return Err(unavailable());
                }
                bytes.extend_from_slice(&chunk);
            }
            if xml(&bytes, "Error")
                .ok()
                .and_then(|mut fields| fields.remove("Code"))
                .as_deref()
                == Some("NoSuchUpload")
            {
                return Ok(());
            }
        }
        Err(unavailable())
    }
    fn upload_id(id: &str) -> Result<()> {
        if id.is_empty() || id.len() > 1024 || id.chars().any(char::is_control) {
            Err(integrity())
        } else {
            Ok(())
        }
    }
}
