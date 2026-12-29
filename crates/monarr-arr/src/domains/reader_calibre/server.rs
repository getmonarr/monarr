//! Calibre Content Server command protocol. The server owns its database,
//! layout, caches and locks. Never pass a source path or enable replacement.
use super::*;
use crate::domains::{
    reader_delivery::ReaderDeliveryRequest,
    reader_http::{build_endpoint_url, validate_base_url, ReaderTransportScope},
};
use monarr_core::SecretString;
use monarr_kernel::{read_bounded_json, HttpClientPool};
use reqwest::header::{ACCEPT, CONTENT_TYPE};
use url::Url;

/// Credential-bound client for one approved EPUB and one Calibre library.
/// The account is the target principal. Credentials stay out of Debug, URLs,
/// persisted delivery receipts and error messages.
pub struct ReaderCalibreContentServer {
    db: Database,
    media_file_id: String,
    revision: [u8; 32],
    target: ReaderTarget,
    library: String,
    password: SecretString,
    base_url: Url,
    scope: ReaderTransportScope,
    allow_add_format: bool,
}

impl ReaderCalibreContentServer {
    /// Include the server's library ID in the receipt. Two libraries on the
    /// same instance may use the same numeric book IDs.
    pub fn scoped_instance(instance: &str, library: &str) -> Result<String> {
        if !is_canonical_identifier(instance)
            || !is_canonical_identifier(library)
            || library.len() > 256
            || library.contains(['/', '\\', '?', '#'])
            || matches!(library, "." | ".." | "-")
        {
            return Err(MonarrError::Config(
                "invalid Calibre instance or library".into(),
            ));
        }
        Ok(serde_json::json!([instance, library]).to_string())
    }

    pub fn new(
        db: Database,
        request: &ReaderDeliveryRequest,
        base_url: &str,
        password: SecretString,
        scope: ReaderTransportScope,
    ) -> Result<Self> {
        let target = &request.target;
        let [instance, library]: [String; 2] = serde_json::from_str(&target.instance)
            .map_err(|_| MonarrError::Config("missing scoped Calibre library".into()))?;
        if Self::scoped_instance(&instance, &library)? != target.instance
            || !target.has_complete_identity()
            || target.principal.contains(':')
            || !is_canonical_identifier(&request.media_file_id)
            || password.expose_secret().trim().is_empty()
            || password.expose_secret().chars().any(char::is_control)
        {
            return Err(MonarrError::Config(
                "invalid Calibre target or credentials".into(),
            ));
        }
        let revision = request.revision.filter(|d| *d != [0; 32]).ok_or_else(|| {
            MonarrError::Policy("Calibre delivery requires a pinned file digest".into())
        })?;
        let base_url = validate_base_url(base_url, scope).map_err(|_| {
            MonarrError::Config("invalid Calibre origin for reader network scope".into())
        })?;
        let server = Self {
            db,
            media_file_id: request.media_file_id.clone(),
            revision,
            target: target.clone(),
            library,
            password,
            base_url,
            scope,
            allow_add_format: false,
        };
        server.authorize_readback(target, &request.expectation)?;
        Ok(server)
    }

    pub fn with_add_format_opt_in(mut self, allowed: bool) -> Self {
        self.allow_add_format = allowed;
        self
    }

    // Only the two statically selected v0 commands are reachable. No follow,
    // command retries, library fallback or server diagnostics in error output.
    async fn command(
        &self,
        command: &'static str,
        content_type: &'static str,
        body: Vec<u8>,
    ) -> Result<Value> {
        let mut url = build_endpoint_url(&self.base_url, &["cdb", "cmd", command, "0"])?;
        url.query_pairs_mut()
            .append_pair("library_id", &self.library);
        let pool = HttpClientPool::try_shared()?;
        let client = match self.scope {
            ReaderTransportScope::HttpsPublic => pool.no_redirect_ssrf(),
            ReaderTransportScope::HttpsPrivateLan | ReaderTransportScope::LoopbackFixture => {
                pool.no_redirect_lan_safe()
            }
        };
        let response = client
            .post(url)
            .basic_auth(&self.target.principal, Some(self.password.expose_secret()))
            .header(CONTENT_TYPE, content_type)
            .header(ACCEPT, "application/json")
            .timeout(MAX_CALIBRE_TIMEOUT)
            .body(body)
            .send()
            .await
            .map_err(|_| MonarrError::Network("Calibre Content Server request failed".into()))?;
        if !response.status().is_success() {
            return Err(MonarrError::Network(format!(
                "Calibre Content Server returned HTTP {}",
                response.status().as_u16()
            )));
        }
        let doc = read_bounded_json::<Value>(response, MAX_CALIBRE_RESPONSE_BYTES)
            .await
            .map_err(|_| MonarrError::Parse("invalid Calibre Content Server response".into()))?;
        if doc.get("err").is_some() || doc.get("result").is_none() {
            return Err(MonarrError::Policy(
                "Calibre Content Server rejected command".into(),
            ));
        }
        Ok(doc["result"].clone())
    }

    async fn snapshot(&self, id: u64) -> Result<Value> {
        let body = serde_json::to_vec(&serde_json::json!([
            ["id", "identifiers", "formats"],
            null,
            true,
            format!("id:{id}"),
            2
        ]))
        .map_err(|_| MonarrError::Internal("unable to encode Calibre list command".into()))?;
        let result = self.command("list", "application/json", body).await?;
        if result["book_ids"] != serde_json::json!([id]) {
            return Err(MonarrError::Policy(
                "expected one exact Calibre book".into(),
            ));
        }
        let key = id.to_string();
        let data = &result["data"];
        let identifiers = &data["identifiers"][&key];
        let formats = &data["formats"][&key];
        if !identifiers.is_object()
            || !formats.as_array().is_some_and(|values| {
                values
                    .iter()
                    .all(|v| v.as_str().is_some_and(is_canonical_identifier))
            })
        {
            return Err(MonarrError::Parse(
                "missing Calibre identifiers or formats".into(),
            ));
        }
        Ok(serde_json::json!([{"id":id,"identifiers":identifiers,"formats":formats}]))
    }
}

// MessagePack [book_id, [name, binary], format, replace]. Read only from the
// approved handle and verify the actual bytes that will leave the process.
fn encode_add_format(mut file: File, book_id: u64, revision: [u8; 32]) -> Result<Vec<u8>> {
    use rmp::encode::{write_array_len, write_bin_len, write_bool, write_str, write_uint};
    let metadata = file.metadata()?;
    let size = metadata.len();
    if !metadata.is_file() || !(1..=MAX_EPUB_STAGE_BYTES).contains(&size) {
        return Err(MonarrError::Policy("invalid Calibre EPUB size".into()));
    }
    let mut body = Vec::with_capacity(size as usize + 64);
    let fail = |_| MonarrError::Internal("unable to encode Calibre add_format".into());
    write_array_len(&mut body, 4).map_err(fail)?;
    write_uint(&mut body, book_id).map_err(fail)?;
    write_array_len(&mut body, 2).map_err(fail)?;
    write_str(&mut body, "book.epub").map_err(fail)?;
    write_bin_len(&mut body, size as u32).map_err(fail)?;
    let start = body.len();
    file.rewind()?;
    file.take(size + 1).read_to_end(&mut body)?;
    if body.len() - start != size as usize
        || <[u8; 32]>::from(Sha256::digest(&body[start..])) != revision
    {
        return Err(MonarrError::Policy(
            "Calibre upload differs from the claimed revision".into(),
        ));
    }
    write_str(&mut body, "EPUB").map_err(fail)?;
    write_bool(&mut body, false)?;
    Ok(body)
}

#[async_trait]
impl ReaderDeliveryTransport for ReaderCalibreContentServer {
    fn authorize_delivery(
        &self,
        target: &ReaderTarget,
        expectation: &ReaderExpectation,
    ) -> Result<()> {
        self.authorize_readback(target, expectation)?;
        if !self.allow_add_format {
            return Err(MonarrError::Policy(
                "Calibre add_format requires explicit opt-in".into(),
            ));
        }
        Ok(())
    }

    fn authorize_readback(
        &self,
        target: &ReaderTarget,
        expectation: &ReaderExpectation,
    ) -> Result<()> {
        if target != &self.target
            || !expectation.is_valid()
            || !matches!(expectation, ReaderExpectation::Calibre {format, ..} if format.eq_ignore_ascii_case("EPUB"))
            || target
                != &ReaderTarget::from_expectation(
                    &target.principal,
                    &target.instance,
                    target.edition.clone(),
                    &target.identity,
                    expectation,
                )
        {
            return Err(MonarrError::Policy(
                "Calibre request does not match the pinned EPUB target".into(),
            ));
        }
        Ok(())
    }

    async fn refresh(&self, target: &ReaderTarget, expectation: &ReaderExpectation) -> Result<()> {
        self.authorize_delivery(target, expectation)?;
        let ReaderExpectation::Calibre {
            book_id,
            identifier_key,
            identifier_value,
            format,
        } = expectation
        else {
            return Err(MonarrError::Policy("expected a Calibre target".into()));
        };
        let (identity, file) =
            approved_source(&self.db, &self.media_file_id, target, self.revision).await?;
        if identity != target.identity {
            return Err(MonarrError::Policy(
                "Calibre media belongs to another catalog item".into(),
            ));
        }
        verify_pre_add_state(
            &self.snapshot(*book_id).await?,
            *book_id,
            identifier_key,
            identifier_value,
            format,
        )?;
        let id = *book_id;
        let revision = self.revision;
        let body = tokio::task::spawn_blocking(move || encode_add_format(file, id, revision))
            .await
            .map_err(|_| MonarrError::Internal("Calibre upload preparation failed".into()))??;
        if self
            .db
            .reader_delivery_status(&self.media_file_id, target.digest(), revision)
            .await?
            != Some(ReaderDeliveryAction::ReadBack)
        {
            return Err(MonarrError::Policy("Calibre delivery claim changed".into()));
        }
        if self
            .command("add_format", "application/x-msgpack", body)
            .await?
            != Value::Bool(true)
        {
            return Err(MonarrError::Policy(
                "Calibre declined the EPUB without replacing an existing format".into(),
            ));
        }
        // ReaderDelivery immediately performs readback before confirmation.
        Ok(())
    }

    async fn readback(
        &self,
        target: &ReaderTarget,
        expectation: &ReaderExpectation,
    ) -> Result<ReaderReadback> {
        self.authorize_readback(target, expectation)?;
        let ReaderExpectation::Calibre { book_id, .. } = expectation else {
            return Err(MonarrError::Policy("expected a Calibre target".into()));
        };
        Ok(ReaderReadback {
            primary: self.snapshot(*book_id).await?,
            progress: None,
        })
    }
}
