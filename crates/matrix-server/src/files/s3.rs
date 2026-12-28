//! Optional uploads for an HTTP gateway that authenticates users.
use super::*;
use axum::{
    extract::{Request, State},
    http::StatusCode,
    middleware::Next,
    response::Response,
};
use object_store::{
    ObjectStoreExt,
    aws::{AmazonS3, AmazonS3Builder},
    path::Path as Key,
    signer::{Method, Signer},
};
use serde_json::{Value, json};
use subtle::ConstantTimeEq;

pub struct Storage {
    client: AmazonS3,
    bucket: String,
    bearer: String,
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Upload {
    pub size: u64,
    /// Lowercase hexadecimal SHA-256.
    pub sha256: String,
    pub mime_type: Option<String>,
}

#[derive(Clone, Copy)]
pub struct Subject(pub(super) [u8; 32]);

pub(crate) async fn authenticate(
    State(storage): State<Arc<Storage>>,
    mut request: Request,
    next: Next,
) -> Result<Response, StatusCode> {
    let headers = request.headers();
    let single = |name: &str| {
        let mut values = headers.get_all(name).iter();
        let value = values.next()?.to_str().ok()?;
        values.next().is_none().then_some(value)
    };
    let key = single("authorization")
        .and_then(|v| v.strip_prefix("Bearer "))
        .ok_or(StatusCode::UNAUTHORIZED)?;
    let user = single("x-forwarded-user").ok_or(StatusCode::UNAUTHORIZED)?;
    if !bool::from(key.as_bytes().ct_eq(storage.bearer.as_bytes()))
        || headers.contains_key("x-mcp-identity")
        || user.is_empty()
        || user.trim() != user
        || user.len() > 512
        || user.contains(',')
    {
        return Err(StatusCode::UNAUTHORIZED);
    }
    let subject = Subject(sha256(user.as_bytes()));
    request.extensions_mut().insert(subject);
    Ok(next.run(request).await)
}

impl Storage {
    pub fn configure() -> anyhow::Result<Option<Arc<Self>>> {
        use anyhow::{anyhow, ensure};
        let Some(endpoint) = std::env::var_os("MATRIX_S3_ENDPOINT") else {
            return Ok(None);
        };
        let endpoint = validate_public_origin(endpoint.to_str().unwrap_or_default())
            .map_err(|_| anyhow!("invalid S3 origin"))?;
        ensure!(endpoint.starts_with("https://"), "S3 requires HTTPS");
        let bearer = std::env::var("MATRIX_AGW_BEARER")?;
        let bucket = std::env::var("MATRIX_S3_BUCKET")?;
        let region = std::env::var("MATRIX_S3_REGION")?;
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Credentials {
            access_key_id: String,
            secret_access_key: String,
        }
        let keys: Credentials = serde_json::from_str(&std::env::var("MATRIX_S3_CREDENTIALS_JSON")?)
            .map_err(|_| anyhow!("invalid S3 credential envelope"))?;
        ensure!(
            !bearer.trim().is_empty()
                && !bucket.is_empty()
                && !region.is_empty()
                && !keys.access_key_id.is_empty()
                && !keys.secret_access_key.is_empty(),
            "incomplete S3 configuration"
        );
        let client = AmazonS3Builder::new()
            .with_endpoint(endpoint)
            .with_bucket_name(&bucket)
            .with_region(region)
            .with_access_key_id(keys.access_key_id)
            .with_secret_access_key(keys.secret_access_key)
            .with_virtual_hosted_style_request(false)
            .build()
            .map_err(|_| anyhow!("invalid S3 configuration"))?;
        Ok(Some(Self::new(client, bucket, bearer)))
    }

    pub fn new(client: AmazonS3, bucket: String, bearer: String) -> Arc<Self> {
        Arc::new(Self {
            client,
            bucket,
            bearer,
        })
    }

    pub(crate) async fn prepare(
        &self,
        plane: &FilePlane,
        subject: Subject,
        upload: Upload,
    ) -> Result<Value, FileError> {
        let hash = upload.sha256.as_bytes();
        if hash.len() != 64
            || !hash
                .iter()
                .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
        {
            return Err(FileError::DigestMismatch);
        }
        let mut digest = [0u8; 32];
        for (index, byte) in digest.iter_mut().enumerate() {
            *byte = u8::from_str_radix(&upload.sha256[index * 2..index * 2 + 2], 16)
                .map_err(|_| FileError::DigestMismatch)?;
        }
        let params = AuthorizeUploadParams {
            size: Some(upload.size),
            mime_type: upload.mime_type,
            digest: Some(FileDigest {
                algorithm: "sha-256".into(),
                value: base64_url(&digest),
            }),
            name: None,
        };
        let (id, url, ttl) = self
            .issue(plane, &params, Authority::Subject(subject.0))
            .await?;
        let key = format!("in/{id}");
        Ok(
            json!({"file":{"uri":format!("s3://{}/{key}",self.bucket),"bucket":self.bucket,"key":key,
            "size":upload.size,"sha256":upload.sha256,"mimeType":params.mime_type},
            "upload":{"method":"PUT","url":url,"headers":{"content-length":upload.size.to_string()},"expires_in_seconds":ttl.as_secs()}}),
        )
    }

    async fn issue(
        &self,
        plane: &FilePlane,
        params: &AuthorizeUploadParams,
        authority: Authority,
    ) -> Result<(String, String, Duration), FileError> {
        let (id, _) = plane.reserve(params, authority)?;
        let key = format!("in/{id}");
        let ttl = plane.config.ttl.min(Duration::from_secs(600));
        let url = self
            .client
            .signed_url(Method::PUT, &Key::from(key.clone()), ttl)
            .await
            .map_err(|_| {
                // No grant was issued. Retire the unused ticket unless it already expired.
                drop(plane.claim(&id, authority));
                FileError::Staging("could not sign S3 upload".into())
            })?;
        Ok((id, url.into(), ttl))
    }

    pub(crate) async fn stage(
        &self,
        plane: &FilePlane,
        subject: Subject,
        uri: &str,
    ) -> Result<String, FileError> {
        let id = uri
            .strip_prefix(&format!("s3://{}/in/", self.bucket))
            .ok_or(FileError::UnknownTicket)?;
        self.confirm(plane, id, Authority::Subject(subject.0)).await
    }

    async fn confirm(
        &self,
        plane: &FilePlane,
        id: &str,
        authority: Authority,
    ) -> Result<String, FileError> {
        // A claim checks owner and expiry and consumes the ticket before any I/O.
        let (ticket, _slot) = plane
            .claim(id, authority)
            .map_err(|_| FileError::UnknownTicket)?;
        tokio::time::timeout(plane.config.ttl, async {
            let object = self
                .client
                .get(&Key::from(format!("in/{id}")))
                .await
                .map_err(|_| FileError::Staging("could not read S3 upload".into()))?;
            use futures_util::TryStreamExt;
            let chunks = object.into_stream().map_err(|_| "S3 stream interrupted");
            plane.stream_into(&ticket, chunks).await
        })
        .await
        .map_err(|_| FileError::Expired)??;
        Ok(format!("{STAGED_PREFIX}{}", ticket.staged_id))
    }
}

pub(crate) const FILES: &str = "io.modelcontextprotocol/files";

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct UploadArgs {
    file: FileInput,
}

#[derive(Deserialize, Serialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[schemars(inline, extend("x-mcp-file" = {}))]
struct FileInput {
    #[schemars(length(min = 1, max = 128))]
    id: String,
    name: String,
    mime_type: String,
    #[schemars(range(min = 1))]
    size: u64,
    digest: DigestInput,
}

#[derive(Deserialize, Serialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct DigestInput {
    #[schemars(extend("const"="sha-256"))]
    algorithm: String,
    value: String,
}

impl Storage {
    pub(crate) async fn negotiated_upload(
        &self,
        plane: &FilePlane,
        caller: Subject,
        request: rmcp::model::CallToolRequestParams,
    ) -> Result<rmcp::model::CallToolResponse, rmcp::ErrorData> {
        use rmcp::model::{CallToolResult, InputRequiredResult, MetaObject};
        let invalid =
            || rmcp::ErrorData::invalid_params("Invalid upload arguments or retry state", None);
        let mut args = Value::Object(request.arguments.unwrap_or_default());
        // JSON Schema treats an integral decimal and the equivalent integer alike.
        if let Some(size) = args.pointer_mut("/file/size")
            && size.is_f64()
            && let Some(n) = size.as_f64()
            && n.fract() == 0.0
            && (0.0..=9007199254740991.0).contains(&n)
        {
            *size = json!(n as u64);
        }
        let file = serde_json::from_value::<UploadArgs>(args)
            .map_err(|_| invalid())?
            .file;
        if file.size == 0
            || !(1..=128).contains(&file.id.chars().count())
            || file.digest.algorithm != "sha-256"
        {
            return Err(invalid());
        }
        // Only this tool can claim a draft ticket. Typed serialization fixes member order.
        let authority = Authority::Draft {
            owner: caller.0,
            arguments: sha256(&serde_json::to_vec(&file).map_err(|_| invalid())?),
        };
        if let Some(id) = request.request_state {
            return match self.confirm(plane, &id, authority).await {
                Ok(uri) => Ok(CallToolResult::structured(
                    json!({"file":{"uri":uri,"mimeType":file.mime_type,"size":file.size}}),
                )
                .into()),
                Err(FileError::UnknownTicket) => Err(invalid()),
                Err(error) => Ok(CallToolResult::error(vec![rmcp::model::ContentBlock::text(
                    error.public_code(),
                )])
                .into()),
            };
        }
        let params = AuthorizeUploadParams {
            size: Some(file.size),
            mime_type: Some(file.mime_type),
            digest: Some(FileDigest {
                algorithm: file.digest.algorithm,
                value: file.digest.value,
            }),
            name: Some(file.name),
        };
        let started = std::time::SystemTime::now();
        let (id, url, ttl) = self
            .issue(plane, &params, authority)
            .await
            .map_err(|e| rmcp::ErrorData::invalid_params(e.public_code(), None))?;
        let expiry = chrono::DateTime::<chrono::Utc>::from(started + ttl);
        let mut meta = MetaObject::new();
        let target = json!({
            "fileId": file.id, "url": url, "credentials": "omit",
            "expiresAt": expiry.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
        });
        meta.insert(FILES.into(), json!({"uploads": [target]}));
        Ok(InputRequiredResult::from_request_state(id)
            .with_meta(meta)
            .into())
    }
}
