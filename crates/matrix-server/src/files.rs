//! The governed transfer plane: media arrives here instead of in a tool argument.
//!
//! Native transfers are **pushed** to this server. A trusted intermediary asks
//! for an upload authorization, this server mints a single-use ticket and hands back a
//! descriptor pointing at its own ingest route, and the intermediary streams the bytes
//! there. Only then does an ordinary `matrix_submit_asset` call name the staged source.
//!
//! The optional S3 endpoint reads only keys minted for its authenticated subject
//! from the operator's store. Both paths use the same one-use tickets and verifier.
//!
//! The plane is off unless an operator configures a public origin. Off means the
//! authorization method answers method-not-found, which is exactly what a file-aware
//! intermediary reads as "no native file transfer", so the default posture costs nothing.

pub mod s3;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;
use thiserror::Error;
use tokio::io::AsyncWriteExt;
use tokio::time::Instant;

/// Scheme and authority this server mints for a staged source.
///
/// Self-describing and specific to this server, so `resolve_source` can tell a reference
/// it issued from every other string without consulting configuration. It is not a
/// dereferenceable location and nothing ever treats it as one.
pub const STAGED_PREFIX: &str = "matrix-file://staged/";

/// Header the transfer credential travels in.
///
/// Deliberately not `Authorization`. The ingest route is meant to sit behind the same
/// authenticated boundary as `/mcp`, and a boundary that authenticates callers from
/// `Authorization` would have nowhere to put its own credential once this one claimed
/// that header — it would reject the transfer before this server ever saw it. A
/// dedicated name lets both travel on the same request, and it is still a header rather
/// than part of the URL, which is the property that keeps it out of proxy access logs.
pub const TRANSFER_CREDENTIAL_HEADER: &str = "Matrix-Transfer-Credential";

/// Bytes of entropy in a ticket identifier and in a transfer credential.
///
/// The engine's ordinary handles are a process token plus a counter and are documented as
/// "not a security boundary". A transfer credential is one, and this server has no client
/// authentication to fall back on, so these come from the platform CSPRNG instead.
const TOKEN_BYTES: usize = 32;

#[derive(Debug, Error)]
pub enum FileError {
    #[error(
        "nothing matches that reference: it was never issued, is in use, was already used, or has expired"
    )]
    UnknownTicket,

    #[error("the transfer needs the {TRANSFER_CREDENTIAL_HEADER} header from its authorization")]
    NoCredential,

    #[error(
        "that reference was issued with another credential, to another caller or for other arguments"
    )]
    BadCredential,

    #[error("that reference has expired")]
    Expired,

    #[error("{staged} sources are already staged; consume or expire one first")]
    TooManyStaged { staged: usize },

    #[error("declared size {declared} is over the {limit}-byte source ceiling")]
    DeclaredTooLarge { declared: u64, limit: u64 },

    #[error("the transfer carried {actual} bytes, {declared} were declared")]
    SizeMismatch { actual: u64, declared: u64 },

    #[error("the transfer's SHA-256 digest is {actual}, {declared} was declared")]
    DigestMismatch { actual: String, declared: String },

    #[error("the declared digest is not a SHA-256 value in the documented encoding: {0}")]
    BadDigest(String),

    #[error("unsupported digest algorithm {0:?}")]
    UnsupportedDigest(String),

    #[error("staging failed: {0}")]
    Staging(String),
}

impl FileError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::UnknownTicket => "matrix_file_unknown_ticket",
            Self::NoCredential => "matrix_file_no_credential",
            Self::BadCredential => "matrix_file_bad_credential",
            Self::Expired => "matrix_file_expired",
            Self::TooManyStaged { .. } => "matrix_file_too_many_staged",
            Self::DeclaredTooLarge { .. } => "matrix_file_declared_too_large",
            Self::SizeMismatch { .. } => "matrix_file_size_mismatch",
            Self::DigestMismatch { .. } => "matrix_file_digest_mismatch",
            Self::BadDigest(_) => "matrix_file_bad_digest",
            Self::UnsupportedDigest(_) => "matrix_file_unsupported_digest",
            Self::Staging(_) => "matrix_file_staging_failed",
        }
    }

    /// HTTP status for the ingest route.
    pub fn http_status(&self) -> axum::http::StatusCode {
        use axum::http::StatusCode;
        match self {
            Self::UnknownTicket | Self::NoCredential | Self::BadCredential | Self::Expired => {
                StatusCode::FORBIDDEN
            }
            Self::TooManyStaged { .. } => StatusCode::SERVICE_UNAVAILABLE,
            Self::DeclaredTooLarge { .. } | Self::SizeMismatch { .. } => {
                StatusCode::PAYLOAD_TOO_LARGE
            }
            Self::DigestMismatch { .. } | Self::BadDigest(_) | Self::UnsupportedDigest(_) => {
                StatusCode::BAD_REQUEST
            }
            Self::Staging(_) => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }
}

/// A SEP-2631 digest. Only SHA-256 is accepted; the value is base64url without padding.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileDigest {
    pub algorithm: String,
    pub value: String,
}

/// Params of `files/authorizeUpload`.
///
/// Every field is optional in the draft. `_meta` carries the caller's file capability
/// declaration, which this server deliberately does not read: the pinned MCP library
/// cannot express that member in its typed client capabilities, so a caller that
/// negotiated the current protocol has it stripped before it arrives. Gating on it would
/// refuse callers that are behaving correctly.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuthorizeUploadParams {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub mime_type: Option<String>,
    #[serde(default)]
    pub size: Option<u64>,
    #[serde(default)]
    pub digest: Option<FileDigest>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FileValue {
    pub uri: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mime_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub digest: Option<FileDigest>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TransferDescriptor {
    pub transport: &'static str,
    pub method: &'static str,
    pub url: String,
    pub headers: HashMap<String, String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct AuthorizeUploadResult {
    pub file: FileValue,
    pub upload: TransferDescriptor,
}

#[derive(Clone, Copy)]
enum Authority {
    Native([u8; 32]),
    Subject([u8; 32]),
    Draft {
        owner: [u8; 32],
        arguments: [u8; 32],
    },
}

impl Authority {
    fn matches(&self, other: &Self) -> bool {
        match (self, other) {
            (
                Self::Draft {
                    owner: a,
                    arguments: x,
                },
                Self::Draft {
                    owner: b,
                    arguments: y,
                },
            ) => a == b && x == y,
            (Self::Native(a), Self::Native(b)) | (Self::Subject(a), Self::Subject(b)) => {
                subtle::ConstantTimeEq::ct_eq(&a[..], &b[..]).into()
            }
            _ => false,
        }
    }
}

/// An outstanding authorization: somewhere to put bytes and the terms they must meet.
struct Ticket {
    authority: Authority,
    partial: PathBuf,
    final_path: PathBuf,
    /// The reference a tool call redeems. Independent of the upload identifier, which
    /// travels in a URL and therefore in proxy logs.
    staged_id: String,
    /// The exact size to verify against, present only when the caller stated one.
    declared_size: Option<u64>,
    /// What may be streamed at most, always present. Equals `declared_size` when there
    /// is one and the source ceiling otherwise.
    ceiling: u64,
    declared_digest: Option<[u8; 32]>,
    media_type: String,
    expires_at: Instant,
    /// Set once the staged source is recorded, which is the moment something else starts
    /// owning the final file.
    published: std::sync::atomic::AtomicBool,
}

/// Holds an in-flight slot for exactly as long as its transfer runs.
///
/// The release is in `Drop` rather than on the return path because a transfer can end
/// without returning: an HTTP request future is dropped when its client disconnects, and
/// the sweeper deliberately leaves in-flight entries alone so it cannot unlink a partial
/// still being written. Anything that leaked here would leak until the process restarted.
struct InFlight {
    tickets: Arc<Mutex<HashMap<String, TicketState>>>,
    id: String,
}

impl Drop for InFlight {
    fn drop(&mut self) {
        if let Ok(mut tickets) = self.tickets.lock() {
            tickets.remove(&self.id);
        }
    }
}

/// Whether an authorization is waiting for its transfer or already running one.
///
/// Both occupy a slot. An in-flight transfer that vanished from this map would be
/// counted by nothing while still holding a partial file and a connection.
enum TicketState {
    /// Boxed: an in-flight slot carries no data, and an unboxed ticket would make every
    /// entry in the map the size of the largest one.
    Idle(Box<Ticket>),
    InFlight,
}

impl Drop for Ticket {
    /// An authorization that never completed leaves nothing behind.
    ///
    /// Both paths, because cancellation can land between the rename and the moment the
    /// staged source is recorded: the partial is gone by then and the final file exists
    /// with nothing in any map pointing at it — invisible to the sweeper and uncounted.
    /// Once publication has happened the staged source owns that file, so this must not
    /// touch it.
    fn drop(&mut self) {
        let published = self.published.load(std::sync::atomic::Ordering::Acquire);
        for path in [
            Some(&self.partial),
            (!published).then_some(&self.final_path),
        ]
        .into_iter()
        .flatten()
        {
            // An unused authorization has written no file.
            if let Err(e) = std::fs::remove_file(path)
                && e.kind() != std::io::ErrorKind::NotFound
            {
                tracing::warn!(error = %e, path = %path.display(), "could not remove a transfer's file");
            }
        }
    }
}

/// A completed transfer, waiting to be named by a tool call.
///
/// Owns its file: dropping it — on consumption, on expiry, or on shutdown — unlinks the
/// staged bytes, so there is one cleanup path rather than one per outcome.
#[derive(Debug)]
pub struct Staged {
    owner: Option<[u8; 32]>,
    path: PathBuf,
    pub media_type: String,
    pub bytes: u64,
    staged_at: Instant,
    /// Held from the moment a tool call takes this out of the plane until its file is
    /// gone. Between those points the entry is in no map, and without this the bytes
    /// would be counted by nothing while a submission queued for a decode slot — which
    /// is exactly the accounting hole the ticket's in-flight state closes on the other
    /// side. A counter rather than a handle to the plane, so there is no reference cycle
    /// and `Drop` needs no async.
    consuming: Option<Arc<std::sync::atomic::AtomicUsize>>,
}

impl Staged {
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for Staged {
    /// The slot is released even if the unlink failed, and the failure is logged.
    ///
    /// Holding the slot back instead would turn a transient filesystem error into a
    /// permanent loss of capacity: nothing ever retries a `Drop`, so the slot would stay
    /// occupied by a file that may well be gone, and enough of those would wedge the
    /// plane until a restart. Releasing keeps the plane working and bounds the damage to
    /// disk the operator can see — which is why the failure is worth a log line rather
    /// than silence, since it is the only signal that staging is not reclaiming space.
    fn drop(&mut self) {
        if let Err(e) = std::fs::remove_file(&self.path) {
            tracing::warn!(error = %e, path = %self.path.display(), "could not remove a staged file");
        }
        if let Some(consuming) = &self.consuming {
            consuming.fetch_sub(1, std::sync::atomic::Ordering::Release);
        }
    }
}

/// How the transfer plane is configured. Absent public origin means the plane is off.
#[derive(Debug, Clone)]
pub struct FileConfig {
    /// Origin the intermediary will dial, scheme and authority only.
    pub public_origin: String,
    pub staging_dir: PathBuf,
    pub ttl: Duration,
    pub max_staged: usize,
    /// The decoder's own source ceiling, so an over-size transfer is refused at
    /// authorization rather than after it has been moved.
    pub max_source_bytes: u64,
}

pub struct FilePlane {
    config: FileConfig,
    tickets: Arc<Mutex<HashMap<String, TicketState>>>,
    staged: Mutex<HashMap<String, Staged>>,
    /// Sources taken by a tool call whose files still exist. Counted alongside the maps,
    /// so the ceiling bounds bytes on disk rather than bytes in a map.
    consuming: Arc<std::sync::atomic::AtomicUsize>,
}

/// Reject anything that is not a bare origin.
///
/// The descriptor URL is what a trusted intermediary will dial and what its own policy
/// checks; a path, query, or userinfo here would either be dropped or refused there.
/// Failing at startup beats minting descriptors that every transfer rejects.
///
/// Both `https` and `http` are accepted — see the scheme check below for why this server
/// does not judge which is appropriate.
pub fn validate_public_origin(origin: &str) -> Result<String, String> {
    // Parsed rather than pattern-matched. Prefix and character checks admit strings that
    // look like origins without naming one — `https://:` and `https://[::1` among them —
    // and the first sign of that would be an intermediary refusing every descriptor.
    let parsed = url::Url::parse(origin).map_err(|e| format!("is not a URL: {e}"))?;

    // `http` is accepted as well as `https`, and this server does not try to decide
    // whether that is wise. A plaintext origin is only sound where the intermediary
    // reaches this server the same way — over a private segment it already trusts in
    // cleartext — and that is a fact about the deployment's topology, which this process
    // cannot see. It knows only the string it was handed. Enforcement belongs where the
    // knowledge is: the intermediary knows how it dialled and refuses a plaintext
    // descriptor from anywhere else. Refusing `http` here would not add a check, it would
    // only make the arrangement impossible to configure.
    if !matches!(parsed.scheme(), "https" | "http") {
        return Err(format!(
            "must use https, or http on a network the intermediary already trusts in \
             cleartext, got {:?}",
            parsed.scheme()
        ));
    }
    if parsed.host_str().is_none_or(str::is_empty) {
        return Err("must name a host".into());
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("must not carry userinfo".into());
    }
    if !matches!(parsed.path(), "" | "/") || parsed.query().is_some() || parsed.fragment().is_some()
    {
        return Err("must be an origin only, with no path, query, or fragment".into());
    }

    // Rebuilt from the parse so the stored value is exactly what descriptors are built
    // from, with any default port and trailing slash normalised away.
    let host = parsed.host_str().expect("checked above");
    let scheme = parsed.scheme();
    Ok(match parsed.port() {
        Some(port) => format!("{scheme}://{host}:{port}"),
        None => format!("{scheme}://{host}"),
    })
}

fn random_token() -> String {
    let mut bytes = [0u8; TOKEN_BYTES];
    // The platform CSPRNG. A transfer credential is the only authority on the ingest
    // route, and this server has no client authentication behind it.
    getrandom::fill(&mut bytes).expect("platform CSPRNG");
    base64_url(&bytes)
}

/// base64url without padding, the encoding SEP-2631 specifies for a digest value.
fn base64_url(bytes: &[u8]) -> String {
    use base64::Engine as _;
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

fn sha256(bytes: &[u8]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hasher.finalize().into()
}

impl FilePlane {
    pub async fn new(config: FileConfig) -> Result<Arc<Self>, FileError> {
        let existed = tokio::fs::try_exists(&config.staging_dir)
            .await
            .unwrap_or(false);
        tokio::fs::create_dir_all(&config.staging_dir)
            .await
            .map_err(|e| FileError::Staging(format!("creating the staging directory: {e}")))?;
        // Only a directory this server created has its permissions set. Re-chmodding one
        // an operator provisioned would override a deliberate choice, and if the path
        // turned out to be shared it would change it for everything else using it.
        if !existed {
            restrict_directory(&config.staging_dir)?;
        }
        discard_orphans(&config.staging_dir).await?;

        Ok(Arc::new(Self {
            config,
            tickets: Arc::new(Mutex::new(HashMap::new())),
            staged: Mutex::new(HashMap::new()),
            consuming: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        }))
    }

    /// The transport a descriptor declares, taken from the configured origin.
    ///
    /// Both are `&'static str` because both are literals; the origin is validated at
    /// startup, so anything that is not `https` is `http` by elimination.
    fn descriptor_transport(&self) -> &'static str {
        if self.config.public_origin.starts_with("https://") {
            "https"
        } else {
            "http"
        }
    }

    /// Mint a single-use authorization for one transfer.
    pub async fn authorize_upload(
        &self,
        params: AuthorizeUploadParams,
    ) -> Result<AuthorizeUploadResult, FileError> {
        let credential = random_token();
        let (upload_id, staged_id) =
            self.reserve(&params, Authority::Native(sha256(credential.as_bytes())))?;
        self.descriptor(params, credential, upload_id, staged_id)
    }

    fn reserve(
        &self,
        params: &AuthorizeUploadParams,
        authority: Authority,
    ) -> Result<(String, String), FileError> {
        // A size the decoder would refuse costs nothing to refuse now, before any bytes
        // are moved. Declaring one is optional in the draft, so its two jobs are kept
        // apart: `ceiling` always bounds what may be streamed, and `declared_size` is an
        // exact figure to verify against only when the caller actually stated one.
        // Collapsing them would authorize an undeclared transfer and then refuse it
        // unless it happened to be exactly the ceiling.
        if let Some(declared) = params.size
            && declared > self.config.max_source_bytes
        {
            return Err(FileError::DeclaredTooLarge {
                declared,
                limit: self.config.max_source_bytes,
            });
        }
        let ceiling = params.size.unwrap_or(self.config.max_source_bytes);

        let declared_digest = match &params.digest {
            None => None,
            Some(digest) => {
                if !digest.algorithm.eq_ignore_ascii_case("sha-256") {
                    return Err(FileError::UnsupportedDigest(digest.algorithm.clone()));
                }
                Some(decode_digest(&digest.value)?)
            }
        };

        // Three independent secrets, not one reused three times. The upload identifier
        // appears in the descriptor URL and therefore in ordinary proxy access logs; the
        // reference a tool call later redeems must not be derivable from it, because
        // `take` authorizes consumption by that reference alone. Keeping the credential
        // out of the URL while putting the consumption capability in it would have
        // defeated the point.
        let upload_id = random_token();
        let staged_id = random_token();
        let media_type = params
            .mime_type
            .clone()
            .unwrap_or_else(|| "application/octet-stream".into());

        // Both paths are built from minted identifiers, never from anything a caller
        // supplied. The ingest route looks an identifier up in this map and uses the
        // stored path; it never joins a request component onto the staging directory.
        let ticket = Ticket {
            authority,
            partial: self.config.staging_dir.join(format!("{upload_id}.part")),
            final_path: self.config.staging_dir.join(&staged_id),
            staged_id: staged_id.clone(),
            declared_size: params.size,
            ceiling,
            declared_digest,
            media_type: media_type.clone(),
            expires_at: Instant::now() + self.config.ttl,
            published: std::sync::atomic::AtomicBool::new(false),
        };

        // Counted and inserted without releasing the lock in between. Checking the
        // ceiling and then re-acquiring would let concurrent authorizations all observe
        // the same pre-insert count and all pass, which is how a bound on outstanding
        // work turns into no bound at all. Lock order is tickets-then-staged everywhere.
        {
            let mut tickets = self.tickets.lock().expect("transfer state lock");
            let staged = self.staged.lock().expect("transfer state lock");
            let outstanding = tickets.len()
                + staged.len()
                + self.consuming.load(std::sync::atomic::Ordering::Acquire);
            if outstanding >= self.config.max_staged {
                return Err(FileError::TooManyStaged {
                    staged: outstanding,
                });
            }
            tickets.insert(upload_id.clone(), TicketState::Idle(Box::new(ticket)));
        }

        Ok((upload_id, staged_id))
    }

    fn descriptor(
        &self,
        params: AuthorizeUploadParams,
        credential: String,
        upload_id: String,
        staged_id: String,
    ) -> Result<AuthorizeUploadResult, FileError> {
        let url = format!("{}/files/upload/{upload_id}", self.config.public_origin);

        let mut headers = HashMap::new();
        headers.insert(TRANSFER_CREDENTIAL_HEADER.to_string(), credential);

        Ok(AuthorizeUploadResult {
            file: FileValue {
                uri: format!("{STAGED_PREFIX}{staged_id}"),
                name: params.name,
                // Echoed exactly as declared, never substituted: an intermediary refuses a
                // result that alters the metadata it just sent.
                mime_type: params.mime_type,
                size: params.size,
                digest: params.digest,
            },
            upload: TransferDescriptor {
                // The scheme the URL actually uses. A descriptor that declares one
                // protection level and names another is refused by an intermediary that
                // admits plaintext at all — it requires the two to agree, precisely so a
                // transfer cannot run in the clear under a descriptor claiming TLS.
                transport: self.descriptor_transport(),
                method: "PUT",
                url,
                // The only authority on the ingest route. It travels in a header rather
                // than the URL so it stays out of proxy access logs.
                headers,
                // `expiresAt` is deliberately absent. It is optional, client clocks differ,
                // and this endpoint enforces the window itself — publishing a timestamp
                // would add a date formatter without adding enforcement.
            },
        })
    }

    /// Claim an authorization, verifying the credential before taking it in flight.
    ///
    /// Look-up, verification, and the transition happen under one lock, so two concurrent
    /// transfers cannot both claim one authorization and a wrong credential cannot burn
    /// one.
    ///
    /// The entry is left behind as [`TicketState::InFlight`] rather than removed. A
    /// removed entry would be counted by nothing while its transfer was still running,
    /// so a caller could authorize, begin a slow upload to free the slot, and repeat —
    /// accumulating partial files and connections that `max_staged` was supposed to
    /// bound.
    fn claim(&self, id: &str, authority: Authority) -> Result<(Ticket, InFlight), FileError> {
        let mut tickets = self.tickets.lock().expect("transfer state lock");
        let Some(TicketState::Idle(ticket)) = tickets.get(id) else {
            // A transfer already in flight is not claimable twice, and says the same
            // thing to a caller as one that never existed.
            return Err(FileError::UnknownTicket);
        };

        if !ticket.authority.matches(&authority) {
            return Err(FileError::BadCredential);
        }
        if Instant::now() > ticket.expires_at {
            tickets.remove(id);
            return Err(FileError::Expired);
        }

        match tickets.insert(id.to_string(), TicketState::InFlight) {
            Some(TicketState::Idle(ticket)) => Ok((
                *ticket,
                InFlight {
                    tickets: self.tickets.clone(),
                    id: id.to_string(),
                },
            )),
            _ => unreachable!("the idle ticket was matched under this lock"),
        }
    }

    /// Receive one transfer's bytes and stage them if they are what was declared.
    ///
    /// `chunks` is the request body. The declared length is a hint about what should
    /// arrive; the ceiling is enforced against what does, so a body that lies about or
    /// omits its length is cut off rather than trusted.
    pub async fn receive<S, E>(
        &self,
        id: &str,
        credential: &str,
        chunks: S,
    ) -> Result<(), FileError>
    where
        S: futures_util::Stream<Item = Result<bytes::Bytes, E>> + Unpin,
        E: std::fmt::Display,
    {
        // `_slot` releases the in-flight marker when it drops, which happens however this
        // function ends — returning, timing out, or being cancelled because the client
        // disconnected. Releasing it explicitly on the return path would skip the
        // cancellation case entirely, and a cancelled upload would hold one of a very
        // small number of slots until the process restarted.
        let (ticket, _slot) = self.claim(id, Authority::Native(sha256(credential.as_bytes())))?;

        // Bounded in time as well as in bytes. A transfer that stalls without
        // disconnecting is not cancelled by anything, so the same window that expires an
        // unused authorization applies here.
        tokio::time::timeout(self.config.ttl, self.stream_into(&ticket, chunks))
            .await
            .unwrap_or_else(|_| Err(self.stalled()))
    }

    fn stalled(&self) -> FileError {
        FileError::Staging(format!(
            "the transfer took longer than MATRIX_FILE_TTL_SECS ({} s)",
            self.config.ttl.as_secs()
        ))
    }

    async fn stream_into<S, E>(&self, ticket: &Ticket, mut chunks: S) -> Result<(), FileError>
    where
        S: futures_util::Stream<Item = Result<bytes::Bytes, E>> + Unpin,
        E: std::fmt::Display,
    {
        use futures_util::StreamExt as _;

        let mut file = tokio::fs::File::create(&ticket.partial)
            .await
            .map_err(|e| FileError::Staging(format!("creating the staged file: {e}")))?;
        restrict_file(&file).await?;

        let mut written = 0u64;
        let mut hasher = Sha256::new();
        while let Some(chunk) = chunks.next().await {
            let chunk = chunk.map_err(|e| FileError::Staging(format!("reading the body: {e}")))?;
            written = written.saturating_add(chunk.len() as u64);
            // Checked as the bytes arrive rather than afterwards: a declared length is a
            // claim, and a body that exceeds what was authorized must stop costing disk
            // immediately. Undeclared transfers are bounded by the source ceiling.
            if written > ticket.ceiling {
                return Err(FileError::SizeMismatch {
                    actual: written,
                    declared: ticket.ceiling,
                });
            }
            hasher.update(&chunk);
            file.write_all(&chunk)
                .await
                .map_err(|e| FileError::Staging(format!("writing the staged file: {e}")))?;
        }

        file.flush()
            .await
            .map_err(|e| FileError::Staging(format!("flushing the staged file: {e}")))?;
        drop(file);

        // An exact match is required only against a size the caller actually stated.
        if let Some(declared) = ticket.declared_size
            && written != declared
        {
            return Err(FileError::SizeMismatch {
                actual: written,
                declared,
            });
        }
        if let Some(expected) = ticket.declared_digest {
            let actual: [u8; 32] = hasher.finalize().into();
            let matches: bool = subtle::ConstantTimeEq::ct_eq(&actual[..], &expected[..]).into();
            if !matches {
                return Err(FileError::DigestMismatch {
                    actual: base64_url(&actual),
                    declared: base64_url(&expected),
                });
            }
        }

        // The rename is what publishes the bytes. Until it happens the file is a partial
        // that the ticket's own drop removes, so a failed or abandoned transfer can never
        // be named by a tool call.
        tokio::fs::rename(&ticket.partial, &ticket.final_path)
            .await
            .map_err(|e| FileError::Staging(format!("publishing the staged file: {e}")))?;

        self.staged.lock().expect("transfer state lock").insert(
            ticket.staged_id.clone(),
            Staged {
                owner: match ticket.authority {
                    Authority::Native(_) => None,
                    Authority::Subject(owner) | Authority::Draft { owner, .. } => Some(owner),
                },
                path: ticket.final_path.clone(),
                media_type: ticket.media_type.clone(),
                bytes: written,
                staged_at: Instant::now(),
                consuming: None,
            },
        );
        // From here the staged source owns the file, so the ticket's drop must leave it.
        ticket
            .published
            .store(true, std::sync::atomic::Ordering::Release);
        Ok(())
    }

    /// Consume a staged source by the URI this server minted for it.
    ///
    /// Single-use: the entry is removed, so a reference cannot be replayed to decode the
    /// same bytes twice or to outlive the call that named it.
    pub(crate) fn take_for(
        &self,
        uri: &str,
        subject: Option<s3::Subject>,
    ) -> Result<Staged, FileError> {
        let id = uri
            .strip_prefix(STAGED_PREFIX)
            .ok_or(FileError::UnknownTicket)?;
        let ttl = self.config.ttl;

        let mut staged = {
            // The hand-off happens under the staged lock, so anyone counting sees either
            // the map entry or the raised counter and never a gap between them. Releasing
            // first would let a concurrent authorization observe neither and admit work
            // past the ceiling.
            let mut entries = self.staged.lock().expect("transfer state lock");
            let staged = entries.get(id).ok_or(FileError::UnknownTicket)?;
            if staged.owner != subject.map(|s| s.0) {
                return Err(FileError::BadCredential);
            }
            let staged = entries.remove(id).ok_or(FileError::UnknownTicket)?;

            // Checked here rather than left to the sweeper. This reference is the only
            // thing authorizing consumption, so "expiring" has to be a fact about
            // redeeming it; enforcing it on a 30-second cycle would leave it usable for
            // up to that long past its window. Removing the expired entry on the way
            // out lets its file go with it.
            if Instant::now().saturating_duration_since(staged.staged_at) > ttl {
                return Err(FileError::Expired);
            }

            self.consuming
                .fetch_add(1, std::sync::atomic::Ordering::Release);
            staged
        };

        // Keeps occupying the ceiling until its file is gone: a submission can queue for
        // a decode slot for a long time, and the bytes are on disk for all of it.
        staged.consuming = Some(self.consuming.clone());
        Ok(staged)
    }

    #[cfg(test)]
    async fn take(&self, uri: &str) -> Option<Staged> {
        self.take_for(uri, None).ok()
    }

    /// Drop authorizations and staged bytes that outlived their window.
    ///
    /// Both maps are swept: an authorization nobody used holds a partial file, and a
    /// staged source nobody named holds a whole one.
    pub async fn sweep(&self) {
        let now = Instant::now();
        let ttl = self.config.ttl;
        self.tickets
            .lock()
            .expect("transfer state lock")
            .retain(|_, state| match state {
                // An in-flight transfer is bounded by its own receive deadline, not by this
                // sweep: collecting it here would unlink a partial file still being written.
                TicketState::InFlight => true,
                TicketState::Idle(ticket) => now <= ticket.expires_at,
            });
        self.staged
            .lock()
            .expect("transfer state lock")
            .retain(|_, s| now.saturating_duration_since(s.staged_at) <= ttl);
    }

    #[cfg(test)]
    pub async fn buckets(&self) -> (usize, usize, usize) {
        (
            self.tickets.lock().expect("transfer state lock").len(),
            self.staged.lock().expect("transfer state lock").len(),
            self.consuming.load(std::sync::atomic::Ordering::Acquire),
        )
    }
}

fn decode_digest(value: &str) -> Result<[u8; 32], FileError> {
    use base64::Engine as _;
    let raw = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(value)
        .map_err(|e| FileError::BadDigest(format!("{value:?}: {e}")))?;
    raw.try_into().map_err(|raw: Vec<u8>| {
        FileError::BadDigest(format!("{value:?} holds {} bytes, not 32", raw.len()))
    })
}

/// Clear anything a previous process left in the staging directory.
///
/// Every file here belongs to a ticket or a staged source, and both live only in memory.
/// A process that exits without unwinding — SIGTERM, a crash, a container stop — runs no
/// `Drop`, so its partials and unconsumed transfers survive with nothing left that knows
/// about them: invisible to the sweeper, uncounted against the ceiling, and never
/// removed. The next start is the only moment that can reclaim them.
///
/// This makes the directory exclusive to one server instance. Two processes sharing one
/// would delete each other's work in progress, and nothing here coordinates them.
async fn discard_orphans(dir: &Path) -> Result<(), FileError> {
    let mut entries = tokio::fs::read_dir(dir)
        .await
        .map_err(|e| FileError::Staging(format!("reading the staging directory: {e}")))?;

    let mut discarded = 0usize;
    while let Some(entry) = entries
        .next_entry()
        .await
        .map_err(|e| FileError::Staging(format!("listing the staging directory: {e}")))?
    {
        // Only names this server could have minted. A directory should be dedicated to
        // one instance, but "should" is not a reason to delete a file we cannot account
        // for: a misconfiguration that shares the path must cost a wasted transfer, not
        // somebody else's data.
        if is_minted_name(&entry.file_name()) && entry.path().is_file() {
            match tokio::fs::remove_file(entry.path()).await {
                Ok(()) => discarded += 1,
                Err(e) => tracing::warn!(
                    error = %e,
                    path = %entry.path().display(),
                    "could not remove a staged file left by a previous run"
                ),
            }
        }
    }
    if discarded > 0 {
        tracing::info!(discarded, "discarded staged files left by a previous run");
    }
    Ok(())
}

/// Whether a filename is one this server mints: a token, or a token's partial.
///
/// Tokens are [`TOKEN_BYTES`] of base64url without padding, so their alphabet and length
/// are both fixed and nothing else is likely to collide with them.
fn is_minted_name(name: &std::ffi::OsStr) -> bool {
    let Some(name) = name.to_str() else {
        return false;
    };
    let stem = name.strip_suffix(".part").unwrap_or(name);
    stem.len() == TOKEN_BYTES.div_ceil(3) * 4 - (3 - TOKEN_BYTES % 3) % 4
        && stem
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// Owner-only on the staging directory. A newly created one gets `0700`.
#[cfg(unix)]
fn restrict_directory(dir: &Path) -> Result<(), FileError> {
    use std::os::unix::fs::PermissionsExt;
    let permissions = std::fs::Permissions::from_mode(0o700);
    std::fs::set_permissions(dir, permissions)
        .map_err(|e| FileError::Staging(format!("restricting the staging directory: {e}")))
}

#[cfg(not(unix))]
fn restrict_directory(_dir: &Path) -> Result<(), FileError> {
    Ok(())
}

/// Owner-only on a staged file, applied before any byte is written to it.
#[cfg(unix)]
async fn restrict_file(file: &tokio::fs::File) -> Result<(), FileError> {
    use std::os::unix::fs::PermissionsExt;
    file.set_permissions(std::fs::Permissions::from_mode(0o600))
        .await
        .map_err(|e| FileError::Staging(format!("restricting the staged file: {e}")))
}

#[cfg(not(unix))]
async fn restrict_file(_file: &tokio::fs::File) -> Result<(), FileError> {
    Ok(())
}

/// The MCP method a file-aware intermediary calls to obtain a transfer descriptor.
pub const AUTHORIZE_UPLOAD: &str = "files/authorizeUpload";

/// The ingest route: where a trusted intermediary streams the bytes it authorized.
///
/// `PUT` because the descriptor names it, and because the target is one specific
/// authorization rather than a collection.
pub fn ingest_router(plane: Arc<FilePlane>) -> axum::Router {
    axum::Router::new()
        .route("/files/upload/{id}", axum::routing::put(ingest))
        .with_state(plane)
}

async fn ingest(
    axum::extract::State(plane): axum::extract::State<Arc<FilePlane>>,
    axum::extract::Path(id): axum::extract::Path<String>,
    headers: axum::http::HeaderMap,
    body: axum::body::Body,
) -> axum::response::Response {
    use axum::http::StatusCode;
    use axum::response::IntoResponse as _;

    let Some(credential) = presented_credential(&headers) else {
        return refusal(&FileError::NoCredential);
    };

    // `id` is only ever a map key. The path a transfer writes to was minted with the
    // authorization and is stored beside it, so nothing a caller sends is ever joined
    // onto the staging directory.
    match plane
        .receive(&id, credential, body.into_data_stream())
        .await
    {
        // No body, and deliberately nothing about where the bytes went.
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => refusal(&e),
    }
}

/// A refusal: a stable code for programs and the reason for people.
fn refusal(error: &FileError) -> axum::response::Response {
    use axum::response::IntoResponse as _;
    tracing::warn!(code = error.code(), %error, "refused a transfer");
    let body = serde_json::json!({ "error": error.code(), "message": error.to_string() });
    (error.http_status(), axum::Json(body)).into_response()
}

fn presented_credential(headers: &axum::http::HeaderMap) -> Option<&str> {
    headers.get(TRANSFER_CREDENTIAL_HEADER)?.to_str().ok()
}

/// How often expired authorizations and staged sources are collected.
pub const SWEEP_INTERVAL: Duration = Duration::from_secs(30);

pub async fn run_sweeper(plane: Arc<FilePlane>) {
    let mut ticker = tokio::time::interval(SWEEP_INTERVAL);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        ticker.tick().await;
        plane.sweep().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "matrix-files-{}-{}-{name}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or_default()
        ))
    }

    async fn plane(name: &str, max_source_bytes: u64) -> Arc<FilePlane> {
        FilePlane::new(FileConfig {
            public_origin: "https://panel.example".into(),
            staging_dir: scratch(name),
            ttl: Duration::from_secs(300),
            max_staged: 4,
            max_source_bytes,
        })
        .await
        .expect("plane")
    }

    fn body(
        chunks: Vec<&'static [u8]>,
    ) -> impl futures_util::Stream<Item = Result<bytes::Bytes, std::convert::Infallible>> + Unpin
    {
        futures_util::stream::iter(
            chunks
                .into_iter()
                .map(|c| Ok(bytes::Bytes::from_static(c)))
                .collect::<Vec<_>>(),
        )
    }

    fn credential_of(result: &AuthorizeUploadResult) -> String {
        result.upload.headers[TRANSFER_CREDENTIAL_HEADER].clone()
    }

    /// The identifier the ingest route keys on, which lives in the descriptor URL and is
    /// deliberately not the reference a tool call later redeems.
    fn id_of(result: &AuthorizeUploadResult) -> String {
        result
            .upload
            .url
            .rsplit('/')
            .next()
            .expect("upload id")
            .into()
    }

    fn params(size: u64, digest: Option<[u8; 32]>) -> AuthorizeUploadParams {
        AuthorizeUploadParams {
            name: None,
            mime_type: Some("image/gif".into()),
            size: Some(size),
            digest: digest.map(|d| FileDigest {
                algorithm: "sha-256".into(),
                value: base64_url(&d),
            }),
        }
    }

    #[tokio::test]
    async fn an_authorized_transfer_stages_bytes_a_tool_call_can_consume() {
        let plane = plane("roundtrip", 1024).await;
        let payload: &[u8] = b"panel media";
        let authorized = plane
            .authorize_upload(params(payload.len() as u64, Some(sha256(payload))))
            .await
            .expect("authorized");

        plane
            .receive(
                &id_of(&authorized),
                &credential_of(&authorized),
                body(vec![b"panel ", b"media"]),
            )
            .await
            .expect("transfer completes");

        let staged = plane.take(&authorized.file.uri).await.expect("staged");
        assert_eq!(staged.bytes, payload.len() as u64);
        assert_eq!(staged.media_type, "image/gif");
        assert_eq!(std::fs::read(staged.path()).expect("readable"), payload);

        // Single use: the same reference cannot be redeemed twice.
        assert!(plane.take(&authorized.file.uri).await.is_none());
    }

    #[tokio::test]
    async fn a_plaintext_origin_yields_a_descriptor_that_agrees_with_itself() {
        // The transport was a constant while the URL followed the origin, so an http
        // deployment emitted `transport: "https"` against an `http://` URL. An
        // intermediary that admits plaintext at all requires the two to agree —
        // otherwise a transfer could run in the clear under a descriptor claiming TLS —
        // so that descriptor is refused and the plaintext sidecar this release exists
        // to enable would never have worked.
        let plane = FilePlane::new(FileConfig {
            public_origin: "http://matrix-mcp:8080".into(),
            staging_dir: scratch("plaintext-descriptor"),
            ttl: Duration::from_secs(300),
            max_staged: 4,
            max_source_bytes: 1024,
        })
        .await
        .expect("plane");

        let authorized = plane.authorize_upload(params(4, None)).await.expect("ok");
        assert_eq!(authorized.upload.transport, "http");
        assert!(
            authorized
                .upload
                .url
                .starts_with("http://matrix-mcp:8080/files/upload/"),
            "{}",
            authorized.upload.url
        );

        // The declared transport is the URL's scheme, whichever it is.
        let scheme = authorized
            .upload
            .url
            .split_once("://")
            .expect("an absolute URL")
            .0;
        assert_eq!(authorized.upload.transport, scheme);
    }

    #[tokio::test]
    async fn the_descriptor_points_at_the_configured_origin_and_carries_its_own_authority() {
        let plane = plane("descriptor", 1024).await;
        let authorized = plane.authorize_upload(params(4, None)).await.expect("ok");

        assert_eq!(authorized.upload.transport, "https");
        assert_eq!(authorized.upload.method, "PUT");
        assert!(
            authorized.upload.url.starts_with("https://"),
            "the declared transport is the URL's scheme: {}",
            authorized.upload.url
        );
        assert!(
            authorized
                .upload
                .url
                .starts_with("https://panel.example/files/upload/"),
            "{}",
            authorized.upload.url
        );
        assert!(
            authorized
                .upload
                .headers
                .contains_key(TRANSFER_CREDENTIAL_HEADER),
            "the credential travels in a header, not the URL"
        );
        assert!(
            !authorized.upload.headers.contains_key("Authorization"),
            "Authorization is left free for whatever boundary fronts this route"
        );
        assert!(
            !authorized.upload.url.contains(&credential_of(&authorized)),
            "the credential must not appear in the URL"
        );
        // Declared metadata is echoed exactly; an intermediary refuses a result that
        // alters what it sent.
        assert_eq!(authorized.file.size, Some(4));
        assert_eq!(authorized.file.mime_type.as_deref(), Some("image/gif"));
    }

    #[tokio::test]
    async fn a_wrong_credential_is_refused_and_does_not_burn_the_authorization() {
        let plane = plane("badcred", 1024).await;
        let authorized = plane.authorize_upload(params(5, None)).await.expect("ok");
        let id = id_of(&authorized);

        let err = plane
            .receive(&id, "not-the-credential", body(vec![b"hello"]))
            .await
            .expect_err("refused");
        assert_eq!(err.code(), "matrix_file_bad_credential");

        // The real credential still works: a guess must not consume the authorization.
        plane
            .receive(&id, &credential_of(&authorized), body(vec![b"hello"]))
            .await
            .expect("the genuine credential still redeems");
    }

    #[tokio::test]
    async fn an_authorization_cannot_be_replayed() {
        let plane = plane("replay", 1024).await;
        let authorized = plane.authorize_upload(params(5, None)).await.expect("ok");
        let (id, credential) = (id_of(&authorized), credential_of(&authorized));

        plane
            .receive(&id, &credential, body(vec![b"hello"]))
            .await
            .expect("first transfer");
        let err = plane
            .receive(&id, &credential, body(vec![b"hello"]))
            .await
            .expect_err("second transfer must be refused");
        assert_eq!(err.code(), "matrix_file_unknown_ticket");
    }

    #[tokio::test]
    async fn a_body_over_its_declared_size_is_cut_off_rather_than_staged() {
        let plane = plane("oversize", 1024).await;
        let authorized = plane.authorize_upload(params(4, None)).await.expect("ok");

        let err = plane
            .receive(
                &id_of(&authorized),
                &credential_of(&authorized),
                body(vec![b"way", b" past four"]),
            )
            .await
            .expect_err("over the declared size");
        assert_eq!(err.code(), "matrix_file_size_mismatch");
        assert!(
            plane.take(&authorized.file.uri).await.is_none(),
            "nothing may be stageable after a refused transfer"
        );
    }

    #[tokio::test]
    async fn a_body_short_of_its_declared_size_is_refused() {
        let plane = plane("short", 1024).await;
        let authorized = plane.authorize_upload(params(32, None)).await.expect("ok");

        let err = plane
            .receive(
                &id_of(&authorized),
                &credential_of(&authorized),
                body(vec![b"too short"]),
            )
            .await
            .expect_err("under the declared size");
        assert_eq!(err.code(), "matrix_file_size_mismatch");
    }

    #[tokio::test]
    async fn content_that_does_not_match_its_declared_digest_is_refused() {
        let plane = plane("digest", 1024).await;
        let authorized = plane
            .authorize_upload(params(5, Some(sha256(b"other"))))
            .await
            .expect("ok");

        let err = plane
            .receive(
                &id_of(&authorized),
                &credential_of(&authorized),
                body(vec![b"hello"]),
            )
            .await
            .expect_err("digest mismatch");
        assert_eq!(err.code(), "matrix_file_digest_mismatch");
        assert!(plane.take(&authorized.file.uri).await.is_none());
    }

    #[tokio::test]
    async fn a_declared_size_over_the_decoder_ceiling_is_refused_before_any_transfer() {
        let plane = plane("ceiling", 64).await;
        let err = plane
            .authorize_upload(params(65, None))
            .await
            .expect_err("over the source ceiling");
        assert_eq!(err.code(), "matrix_file_declared_too_large");
        assert_eq!(plane.buckets().await, (0, 0, 0), "nothing was minted");
    }

    #[tokio::test]
    async fn outstanding_transfers_are_bounded() {
        let plane = plane("bounded", 1024).await;
        for _ in 0..4 {
            plane.authorize_upload(params(4, None)).await.expect("ok");
        }
        let err = plane
            .authorize_upload(params(4, None))
            .await
            .expect_err("at the ceiling");
        assert_eq!(err.code(), "matrix_file_too_many_staged");
    }

    #[tokio::test]
    async fn a_reference_this_plane_did_not_mint_resolves_to_nothing() {
        let plane = plane("foreign", 1024).await;
        for uri in [
            "https://example.invalid/clip.gif",
            "file:///etc/passwd",
            "matrix-file://staged/not-a-real-identifier",
            "matrix-file://staged/../../etc/passwd",
        ] {
            assert!(
                plane.take(uri).await.is_none(),
                "{uri} must not resolve to anything"
            );
        }
    }

    #[tokio::test]
    async fn an_expired_authorization_is_swept_with_its_partial_file() {
        let plane = FilePlane::new(FileConfig {
            public_origin: "https://panel.example".into(),
            staging_dir: scratch("expiry"),
            ttl: Duration::from_millis(1),
            max_staged: 4,
            max_source_bytes: 1024,
        })
        .await
        .expect("plane");

        let authorized = plane.authorize_upload(params(4, None)).await.expect("ok");
        tokio::time::sleep(Duration::from_millis(20)).await;
        plane.sweep().await;

        assert_eq!(plane.buckets().await, (0, 0, 0));
        let err = plane
            .receive(
                &id_of(&authorized),
                &credential_of(&authorized),
                body(vec![b"four"]),
            )
            .await
            .expect_err("swept");
        assert_eq!(err.code(), "matrix_file_unknown_ticket");
    }

    #[tokio::test]
    async fn a_transfer_that_declares_no_size_is_accepted_and_counted() {
        // Declaring a size is optional in the draft. Folding an absent one into the
        // ceiling and then demanding an exact match would authorize every such transfer
        // and refuse all but a 64 MiB one.
        let plane = plane("nosize", 1024).await;
        let authorized = plane
            .authorize_upload(AuthorizeUploadParams {
                mime_type: Some("image/gif".into()),
                ..AuthorizeUploadParams::default()
            })
            .await
            .expect("authorized without a size");

        plane
            .receive(
                &id_of(&authorized),
                &credential_of(&authorized),
                body(vec![b"eleven byte"]),
            )
            .await
            .expect("an undeclared transfer completes");

        let staged = plane.take(&authorized.file.uri).await.expect("staged");
        assert_eq!(staged.bytes, 11, "the count comes from the bytes");
    }

    #[tokio::test]
    async fn an_undeclared_transfer_is_still_bounded_by_the_source_ceiling() {
        let plane = plane("nosize-ceiling", 4).await;
        let authorized = plane
            .authorize_upload(AuthorizeUploadParams::default())
            .await
            .expect("authorized");

        let err = plane
            .receive(
                &id_of(&authorized),
                &credential_of(&authorized),
                body(vec![b"far more than four"]),
            )
            .await
            .expect_err("over the ceiling");
        assert_eq!(err.code(), "matrix_file_size_mismatch");
    }

    #[tokio::test]
    async fn a_transfer_in_flight_still_occupies_its_slot() {
        // A claimed authorization used to vanish from both maps while its body streamed,
        // so a caller could authorize, start a slow upload to free the slot, and repeat
        // — accumulating partial files the ceiling was meant to bound.
        let plane = FilePlane::new(FileConfig {
            public_origin: "https://panel.example".into(),
            staging_dir: scratch("inflight"),
            ttl: Duration::from_secs(30),
            max_staged: 1,
            max_source_bytes: 1024,
        })
        .await
        .expect("plane");

        let authorized = plane.authorize_upload(params(5, None)).await.expect("ok");
        let (id, credential) = (id_of(&authorized), credential_of(&authorized));

        // A body that does not finish until this fires.
        let (release, held) = tokio::sync::oneshot::channel::<()>();
        let streaming = {
            let plane = plane.clone();
            tokio::spawn(async move {
                let chunks = futures_util::stream::once(async move {
                    let _ = held.await;
                    Ok::<_, std::convert::Infallible>(bytes::Bytes::from_static(b"hello"))
                });
                plane.receive(&id, &credential, Box::pin(chunks)).await
            })
        };

        // Give the transfer time to claim before asking for another slot.
        tokio::time::sleep(Duration::from_millis(50)).await;
        let err = plane
            .authorize_upload(params(5, None))
            .await
            .expect_err("the in-flight transfer still holds the only slot");
        assert_eq!(err.code(), "matrix_file_too_many_staged");

        release.send(()).expect("still receiving");
        streaming
            .await
            .expect("joined")
            .expect("transfer completes");
    }

    #[tokio::test]
    async fn the_upload_url_does_not_reveal_the_reference_a_tool_call_redeems() {
        // The upload identifier is in the descriptor URL and therefore in ordinary proxy
        // access logs. `take` authorizes consumption by the staged reference alone, so
        // deriving one from the other would have handed anyone reading those logs the
        // ability to burn another caller's staged source — while the credential was
        // being carefully kept out of the URL for exactly that reason.
        let plane = plane("distinct-ids", 1024).await;
        let authorized = plane.authorize_upload(params(4, None)).await.expect("ok");

        let upload_id = authorized
            .upload
            .url
            .rsplit('/')
            .next()
            .expect("upload identifier");
        let staged_ref = authorized
            .file
            .uri
            .strip_prefix(STAGED_PREFIX)
            .expect("staged reference");

        assert_ne!(upload_id, staged_ref);
        assert!(!authorized.upload.url.contains(staged_ref));
        assert!(!authorized.file.uri.contains(upload_id));

        // And the URL identifier is not itself redeemable as a reference.
        plane
            .receive(upload_id, &credential_of(&authorized), body(vec![b"four"]))
            .await
            .expect("the transfer still completes");
        assert!(
            plane
                .take(&format!("{STAGED_PREFIX}{upload_id}"))
                .await
                .is_none(),
            "the upload identifier must not redeem the staged source"
        );
        assert!(plane.take(&authorized.file.uri).await.is_some());
    }

    #[tokio::test]
    async fn a_staged_reference_stops_being_redeemable_the_moment_it_expires() {
        // The reference is the only thing authorizing consumption, so its window has to
        // be enforced where it is redeemed. Leaving that to the sweeper kept an expired
        // reference usable for up to a sweep interval — thirty seconds by default.
        let plane = FilePlane::new(FileConfig {
            public_origin: "https://panel.example".into(),
            staging_dir: scratch("stale-take"),
            ttl: Duration::from_millis(30),
            max_staged: 4,
            max_source_bytes: 1024,
        })
        .await
        .expect("plane");

        let authorized = plane.authorize_upload(params(4, None)).await.expect("ok");
        plane
            .receive(
                &id_of(&authorized),
                &credential_of(&authorized),
                body(vec![b"four"]),
            )
            .await
            .expect("transfer completes");

        // Past its window, with no sweep in between.
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert!(
            plane.take(&authorized.file.uri).await.is_none(),
            "an expired reference must not redeem, sweep or no sweep"
        );
        assert_eq!(
            plane.buckets().await,
            (0, 0, 0),
            "and it must not keep occupying a slot"
        );
    }

    #[tokio::test]
    async fn a_cancelled_transfer_gives_its_slot_back() {
        // An HTTP request future is dropped when its client disconnects, so a transfer
        // can end without ever returning. Releasing the slot only on the return path
        // leaked one per cancellation, and the sweeper deliberately leaves in-flight
        // entries alone — so a handful of dropped connections disabled the plane until
        // the process restarted.
        let plane = FilePlane::new(FileConfig {
            public_origin: "https://panel.example".into(),
            staging_dir: scratch("cancelled"),
            ttl: Duration::from_secs(30),
            max_staged: 1,
            max_source_bytes: 1024,
        })
        .await
        .expect("plane");

        let authorized = plane.authorize_upload(params(5, None)).await.expect("ok");

        // A body that never yields, abandoned partway. `timeout` drops the receive
        // future when it elapses, which is what a disconnect does.
        let stalled =
            futures_util::stream::pending::<Result<bytes::Bytes, std::convert::Infallible>>();
        let cancelled = tokio::time::timeout(
            Duration::from_millis(50),
            plane.receive(
                &id_of(&authorized),
                &credential_of(&authorized),
                Box::pin(stalled),
            ),
        )
        .await;
        assert!(
            cancelled.is_err(),
            "the transfer was abandoned, not completed"
        );

        assert_eq!(
            plane.buckets().await,
            (0, 0, 0),
            "an abandoned transfer must not keep its slot"
        );
        plane
            .authorize_upload(params(5, None))
            .await
            .expect("the slot is available again");
    }

    #[tokio::test]
    async fn a_source_a_tool_call_is_holding_still_occupies_the_ceiling() {
        // Between `take` and the decode finishing, the bytes are on disk but in no map.
        // A submission can queue for a decode slot for a long time, so counting only the
        // maps would bound the bookkeeping rather than the storage the ceiling sizes.
        let plane = FilePlane::new(FileConfig {
            public_origin: "https://panel.example".into(),
            staging_dir: scratch("consuming"),
            ttl: Duration::from_secs(30),
            max_staged: 1,
            max_source_bytes: 1024,
        })
        .await
        .expect("plane");

        let authorized = plane.authorize_upload(params(4, None)).await.expect("ok");
        plane
            .receive(
                &id_of(&authorized),
                &credential_of(&authorized),
                body(vec![b"four"]),
            )
            .await
            .expect("transfer completes");

        let held = plane.take(&authorized.file.uri).await.expect("staged");
        assert_eq!(plane.buckets().await, (0, 0, 1), "held, and still counted");

        let err = plane
            .authorize_upload(params(4, None))
            .await
            .expect_err("the held source still occupies the only slot");
        assert_eq!(err.code(), "matrix_file_too_many_staged");

        // Releasing it frees the slot and removes the file.
        let path = held.path().to_path_buf();
        drop(held);
        assert_eq!(plane.buckets().await, (0, 0, 0));
        assert!(!path.exists(), "the staged file is gone with its holder");
        plane
            .authorize_upload(params(4, None))
            .await
            .expect("the slot is free again");
    }

    #[tokio::test]
    async fn files_left_by_a_previous_run_are_discarded_at_startup() {
        // A process killed without unwinding runs no Drop, so its partials survive with
        // nothing in memory that knows about them: invisible to the sweeper and
        // uncounted. Startup is the only moment that can reclaim them.
        let dir = scratch("orphans");
        std::fs::create_dir_all(&dir).expect("dir");
        let orphan = dir.join(format!("{}.part", random_token()));
        std::fs::write(&orphan, b"from a previous process").expect("orphan");

        let _plane = FilePlane::new(FileConfig {
            public_origin: "https://panel.example".into(),
            staging_dir: dir.clone(),
            ttl: Duration::from_secs(30),
            max_staged: 4,
            max_source_bytes: 1024,
        })
        .await
        .expect("plane");

        assert!(!orphan.exists(), "a previous run's file must not survive");
    }

    #[tokio::test]
    async fn startup_leaves_files_this_server_could_not_have_minted() {
        // The directory should be dedicated, but a misconfiguration that shares it must
        // cost a wasted transfer rather than somebody else's data — and it must not
        // silently re-permission a directory the operator provisioned.
        let dir = scratch("shared");
        std::fs::create_dir_all(&dir).expect("dir");
        let bystanders = [
            dir.join("important.log"),
            dir.join("a-shorter-name"),
            dir.join("not base64!!.part"),
        ];
        for path in &bystanders {
            std::fs::write(path, b"someone else's").expect("bystander");
        }
        let minted = dir.join(format!("{}.part", random_token()));
        std::fs::write(&minted, b"ours").expect("minted");

        let _plane = FilePlane::new(FileConfig {
            public_origin: "https://panel.example".into(),
            staging_dir: dir.clone(),
            ttl: Duration::from_secs(30),
            max_staged: 4,
            max_source_bytes: 1024,
        })
        .await
        .expect("plane");

        assert!(!minted.exists(), "our own leftover is discarded");
        for path in &bystanders {
            assert!(path.exists(), "{} must survive", path.display());
        }
    }

    #[test]
    fn only_a_bare_origin_is_accepted_over_either_scheme() {
        assert_eq!(
            validate_public_origin("https://panel.example/").expect("trailing slash trimmed"),
            "https://panel.example"
        );
        // Plaintext is accepted and kept: a descriptor built from it has to name the
        // scheme the intermediary will actually dial, and an intermediary that admits
        // plaintext at all requires the declared transport and the URL to agree.
        assert_eq!(
            validate_public_origin("http://matrix-mcp:8080").expect("plaintext origin"),
            "http://matrix-mcp:8080"
        );
        assert_eq!(
            validate_public_origin("https://panel.example:8443")
                .expect("port is part of an origin"),
            "https://panel.example:8443"
        );
        for bad in [
            "ftp://panel.example",
            "https://user:pw@panel.example",
            "https://panel.example/files",
            "https://panel.example?x=1",
            "panel.example",
            "https://",
            // Shapes a prefix-and-character check waves through while naming no host.
            // The first sign would be an intermediary refusing every descriptor.
            "https://:",
            "https://:8443",
            "https://[::1",
            "https:// panel.example",
        ] {
            assert!(
                validate_public_origin(bad).is_err(),
                "{bad} must be refused"
            );
        }
    }

    #[test]
    fn a_minted_identifier_carries_real_entropy() {
        // Handles elsewhere in this server are a process token plus a counter and are
        // documented as not being a security boundary. These are the boundary.
        let tokens: std::collections::HashSet<String> = (0..64).map(|_| random_token()).collect();
        assert_eq!(tokens.len(), 64, "minted tokens must not repeat");
        assert!(random_token().len() >= 43, "256 bits of base64url");
    }
}
