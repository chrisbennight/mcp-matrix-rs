//! Caller check for the agentgateway endpoint: the shared bearer, or a token
//! that a gateway signs for one caller and this server.

use crate::files::s3::{Storage, Subject};
use anyhow::{Context as _, anyhow, bail, ensure};
use axum::{
    extract::{Request, State},
    http::{HeaderMap, StatusCode},
    middleware::Next,
    response::{IntoResponse, Response},
};
use jsonwebtoken::{
    Algorithm, DecodingKey, Validation, decode, decode_header,
    errors::ErrorKind,
    jwk::{AlgorithmParameters, Jwk, KeyAlgorithm, KeyOperations, PublicKeyUse},
};
use serde::Deserialize;
use std::{sync::Arc, time::Duration};
use subtle::ConstantTimeEq;

/// Who signs the tokens, for whom, and where the public keys are.
#[derive(Clone, Debug)]
pub struct SignedTokenSettings {
    /// Accepted `iss`.
    pub issuer: String,
    /// Address of the issuer's public keys.
    pub jwks_url: reqwest::Url,
    /// Accepted `aud`.
    pub audience: String,
    /// Accepted `act.sub`, the gateway that signed for the caller.
    pub actor: String,
}

impl SignedTokenSettings {
    /// Read the settings, which are set together or not at all.
    pub fn from_env() -> anyhow::Result<Option<Self>> {
        let values = ["ISSUER", "JWKS_URL", "AUDIENCE", "ACTOR"].map(|name| {
            std::env::var(format!("MATRIX_AUTHENTIK_{name}"))
                .ok()
                .filter(|value| !value.trim().is_empty())
        });
        match values {
            [None, None, None, None] => Ok(None),
            [Some(issuer), Some(jwks_url), Some(audience), Some(actor)] => Ok(Some(Self {
                issuer,
                jwks_url: jwks_url
                    .parse()
                    .context("invalid MATRIX_AUTHENTIK_JWKS_URL")?,
                audience,
                actor,
            })),
            _ => bail!("set all four MATRIX_AUTHENTIK_* settings or none"),
        }
    }
}

/// What the agentgateway endpoint accepts.
pub struct CallerAuth {
    bearer: String,
    verifier: Option<TokenVerifier>,
}

struct Caller {
    /// Absent when the shared bearer came without a user.
    user: Option<String>,
    /// The owner of this caller's uploads.
    subject: Subject,
    /// The calling program, which only a signed token names.
    program: Option<String>,
}

impl CallerAuth {
    /// Accept the shared bearer, and signed tokens when they are configured. The signing
    /// keys are loaded here, once; without them this fails.
    pub async fn new(bearer: String, signed: Option<SignedTokenSettings>) -> anyhow::Result<Self> {
        let verifier = match signed {
            Some(settings) => Some(TokenVerifier::load(settings).await?),
            None => None,
        };
        Ok(Self { bearer, verifier })
    }

    /// Name the caller, or say why it is refused.
    fn identify(&self, headers: &HeaderMap) -> anyhow::Result<Caller> {
        let token = single(headers, "authorization")?
            .and_then(|value| value.strip_prefix("Bearer "))
            .context("the Authorization header carries no bearer token")?;
        if token.as_bytes().ct_eq(self.bearer.as_bytes()).into() {
            ensure!(
                !headers.contains_key("x-mcp-identity"),
                "X-MCP-Identity is not accepted with the shared key"
            );
            // The gateway that holds the shared bearer names the user. A caller
            // without a gateway has only the bearer.
            let user = single(headers, "x-forwarded-user")?;
            ensure!(
                user.is_none_or(|user| !user.is_empty()
                    && user.trim() == user
                    && user.len() <= 512
                    && !user.contains(',')),
                "X-Forwarded-User {user:?} is not one user name of at most 512 characters"
            );
            return Ok(Caller {
                user: user.map(Into::into),
                subject: Subject::new("shared key", user),
                program: None,
            });
        }
        let verifier = self
            .verifier
            .as_ref()
            .context("the bearer is not the shared key")?;
        let claims = verifier
            .verify(token)
            .context("the bearer is neither the shared key nor a valid signed token")?;
        Ok(Caller {
            subject: Subject::new("signed token", Some(&claims.sub)),
            user: Some(claims.sub),
            program: claims.act.act.map(|program| program.sub),
        })
    }
}

/// The value of a header that may be absent but not repeated.
fn single<'a>(headers: &'a HeaderMap, name: &str) -> anyhow::Result<Option<&'a str>> {
    let mut values = headers.get_all(name).iter();
    let Some(value) = values.next() else {
        return Ok(None);
    };
    ensure!(values.next().is_none(), "{name} is sent more than once");
    let value = value
        .to_str()
        .with_context(|| format!("{name} is not plain text"))?;
    Ok(Some(value))
}

pub(crate) async fn authenticate(
    State(storage): State<Arc<Storage>>,
    mut request: Request,
    next: Next,
) -> Response {
    match storage.auth.identify(request.headers()) {
        Ok(caller) => {
            tracing::info!(
                user = caller.user.as_deref().unwrap_or("shared-key"),
                program = caller.program,
                "caller"
            );
            request.extensions_mut().insert(caller.subject);
            next.run(request).await
        }
        Err(error) => {
            let reason = format!("caller refused: {error:#}");
            tracing::warn!("{reason}");
            (StatusCode::UNAUTHORIZED, reason).into_response()
        }
    }
}

#[derive(Deserialize)]
struct Claims {
    sub: String,
    act: Actor,
}

/// The gateway that signed the token, and the program that called it.
#[derive(Deserialize)]
struct Actor {
    sub: String,
    act: Option<Program>,
}

#[derive(Deserialize)]
struct Program {
    sub: String,
}

struct TokenVerifier {
    settings: SignedTokenSettings,
    /// The issuer's RS256 keys with their IDs, downloaded once.
    keys: Vec<(Option<String>, DecodingKey)>,
}

#[derive(Deserialize)]
struct KeySet {
    keys: Vec<serde_json::Value>,
}

/// A key and its ID, if it has one, or the reason it cannot verify RS256 signatures. The marks
/// for use, operations and algorithm are those of RFC 7517, sections 4.2 to 4.4.
fn signing_key(jwk: serde_json::Value) -> anyhow::Result<(Option<String>, DecodingKey)> {
    let jwk: Jwk = serde_json::from_value(jwk)?;
    let marks = &jwk.common;
    ensure!(
        matches!(marks.public_key_use, None | Some(PublicKeyUse::Signature)),
        "its use is not signatures"
    );
    ensure!(
        marks
            .key_operations
            .as_ref()
            .is_none_or(|operations| operations.contains(&KeyOperations::Verify)),
        "its operations do not include verify"
    );
    ensure!(
        matches!(jwk.algorithm, AlgorithmParameters::RSA(_))
            && matches!(marks.key_algorithm, None | Some(KeyAlgorithm::RS256)),
        "it is not for RS256"
    );
    let key = DecodingKey::from_jwk(&jwk)?;
    Ok((jwk.common.key_id, key))
}

impl TokenVerifier {
    async fn load(settings: SignedTokenSettings) -> anyhow::Result<Self> {
        let keys = async {
            let client = reqwest::Client::builder()
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .timeout(Duration::from_secs(5))
                .build()?;
            let request = client.get(settings.jwks_url.clone());
            let set: KeySet = request.send().await?.error_for_status()?.json().await?;
            let mut keys = Vec::new();
            let mut unusable = Vec::new();
            for (index, jwk) in set.keys.into_iter().enumerate() {
                match signing_key(jwk) {
                    Ok(key) => keys.push(key),
                    Err(error) => {
                        let reason = format!("key {}: {error:#}", index + 1);
                        tracing::warn!(reason, "skipped a published key");
                        unusable.push(reason);
                    }
                }
            }
            ensure!(
                !keys.is_empty(),
                "the answer has no usable RS256 signing key ({})",
                unusable.join("; ")
            );
            Ok(keys)
        }
        .await
        .with_context(|| {
            format!(
                "signing keys could not be loaded from {}",
                settings.jwks_url
            )
        })?;
        Ok(Self { settings, keys })
    }

    /// Return the claims of a valid token, or the reason to refuse one that is
    /// not RS256 from a published RSA key with the configured issuer, audience
    /// and outermost actor, or that has expired.
    fn verify(&self, token: &str) -> anyhow::Result<Claims> {
        let header = decode_header(token)?;
        ensure!(
            header.alg == Algorithm::RS256,
            "the algorithm is {:?}, not RS256",
            header.alg
        );
        let mut validation = Validation::new(Algorithm::RS256);
        validation.set_issuer(&[&self.settings.issuer]);
        validation.set_audience(&[&self.settings.audience]);
        validation.set_required_spec_claims(&["iss", "sub", "aud", "exp"]);
        validation.validate_nbf = true;
        validation.leeway = 30;
        // A key ID is optional in a token (RFC 7515, section 4.1.4) and on a key, where
        // it also need not be unique (RFC 7517, section 4.5).
        let mut result = Err(anyhow!("unknown signing key {:?}", header.kid));
        for (id, key) in &self.keys {
            if header.kid.is_none() || id.is_none() || header.kid == *id {
                let attempt = decode::<Claims>(token, key, &validation);
                // Another key may have signed it. Any other outcome is final.
                let try_next =
                    matches!(&attempt, Err(e) if *e.kind() == ErrorKind::InvalidSignature);
                result = attempt.map_err(Into::into);
                if !try_next {
                    break;
                }
            }
        }
        let claims = result?.claims;
        ensure!(
            claims.act.sub == self.settings.actor,
            "the actor is {:?}, not {:?}",
            claims.act.sub,
            self.settings.actor
        );
        ensure!(!claims.sub.trim().is_empty(), "the token names no user");
        Ok(claims)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    /// Public half of the test-only key in `tests/testdata/signed-token-rsa.der`.
    const SIGNING_MODULUS: &str = "0q71o24tqXDeBnmqRUlVPp0gpZUmMHE28bV5v4T2xUl5fIGObcM_1dbNjd1u3IGFr1J5HV6hCjXyfJueL6Z5PO19ohNlux3ImlW4cK5IWbA-9bwEIBVP84VhCK7FSKkaKECLdSB5-hqa3MMfH96cvHedeoEIkLZb8Wgo59BYuCFP1UekgUKC4qhUSYF-YxG5BqIzlnZZUIq4iyzPNLbYh_FbAOBwnQOIib63HGNY8MwPyjCQdR0zKTNRmEmx8_lLUCjrO8y1Zt5W-9VxkGDeXLZmmRjGcYPTPxrVZwwAfk2kakk5QXw6dmzfsE0LNLoONUrkXxeb81KyEHnisciO7Q";

    /// A gateway token for alice, with some claims replaced.
    fn signed_token(changes: Value) -> String {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let mut claims = json!({"iss":"https://agw.test","aud":"agw-display","sub":"alice","exp":now + 240,
            "act":{"sub":"gateway","act":{"sub":"program"}}});
        claims
            .as_object_mut()
            .unwrap()
            .extend(changes.as_object().unwrap().clone());
        let mut header = jsonwebtoken::Header::new(Algorithm::RS256);
        header.kid = Some("test".into());
        let key = jsonwebtoken::EncodingKey::from_rsa_der(include_bytes!(
            "../tests/testdata/signed-token-rsa.der"
        ));
        jsonwebtoken::encode(&header, &claims, &key).unwrap()
    }

    #[tokio::test]
    async fn the_gateway_endpoint_accepts_the_shared_bearer_or_a_signed_token() {
        let jwks = json!({"keys":[{"kty":"RSA","alg":"RS256","use":"sig","kid":"test","n":SIGNING_MODULUS,"e":"AQAB"},
            {"kty":"RSA","use":"enc","kid":"use","n":SIGNING_MODULUS,"e":"AQAB"},
            {"kty":"RSA","key_ops":["encrypt"],"kid":"operations","n":SIGNING_MODULUS,"e":"AQAB"},
            {"kty":"RSA","alg":"RS512","kid":"algorithm","n":SIGNING_MODULUS,"e":"AQAB"},
            {"kty":"RSA","kid":"malformed","n":"!","e":"AQAB"},
            {"kty":"unknown","kid":"type"}]});
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        // The server loads the keys at start-up, so they are served first.
        let keys =
            axum::Router::new().route("/jwks", axum::routing::get(|| async { axum::Json(jwks) }));
        let key_server = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let signed_by = |jwks_url: String| SignedTokenSettings {
            issuer: "https://agw.test".into(),
            jwks_url: jwks_url.parse().unwrap(),
            audience: "agw-display".into(),
            actor: "gateway".into(),
        };
        let settings = signed_by(format!("http://{}/jwks", key_server.local_addr().unwrap()));
        tokio::spawn(async move { axum::serve(key_server, keys).await.unwrap() });
        let client = object_store::aws::AmazonS3Builder::new()
            .with_bucket_name("media")
            .build()
            .unwrap();
        let auth = CallerAuth::new("fixture".into(), Some(settings))
            .await
            .unwrap();
        let keys = &auth.verifier.as_ref().unwrap().keys;
        assert!(
            keys.iter().map(|(id, _)| id.as_deref()).eq([Some("test")]),
            "only the key for RS256 signatures is used"
        );
        let storage = Storage::new(client, "media".into(), auth);
        let app = axum::Router::new()
            .route("/mcp/agw", axum::routing::post(|| async { "in" }))
            .layer(axum::middleware::from_fn_with_state(
                storage.clone(),
                authenticate,
            ));
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let identify = |token: &str, user: Option<&str>| {
            let mut headers = HeaderMap::new();
            headers.insert("authorization", format!("Bearer {token}").parse().unwrap());
            if let Some(user) = user {
                headers.insert("x-forwarded-user", user.parse().unwrap());
            }
            let caller = storage.auth.identify(&headers).unwrap();
            (caller.user, caller.program, caller.subject)
        };
        let shared = |user| Subject::new("shared key", user);
        assert!(identify("fixture", None) == (None, None, shared(None)));
        assert!(
            identify("fixture", Some("bob")) == (Some("bob".into()), None, shared(Some("bob")))
        );
        let signed = signed_token(json!({}));
        let (user, program, subject) = identify(&signed, Some("bob"));
        assert_eq!(
            (user.as_deref(), program.as_deref()),
            (Some("alice"), Some("program"))
        );
        assert!(subject != shared(Some("alice")) && shared(None) != shared(Some("shared-key")));

        let post = async |token: &str| {
            let reply = reqwest::Client::new()
                .post(format!("{base}/mcp/agw"))
                .bearer_auth(token)
                .send()
                .await
                .unwrap();
            (reply.status().as_u16(), reply.text().await.unwrap())
        };
        for token in ["fixture", &signed] {
            assert_eq!(post(token).await, (200, "in".into()));
        }
        for (token, reason) in [
            (signed_token(json!({"aud":"agw-other"})), "InvalidAudience"),
            (
                signed_token(json!({"act":{"sub":"other"}})),
                r#"the actor is "other", not "gateway""#,
            ),
            (signed_token(json!({"exp":1})), "ExpiredSignature"),
            ("wrong".to_owned(), "InvalidToken"),
        ] {
            let (status, body) = post(&token).await;
            assert_eq!(status, 401);
            assert!(body.ends_with(reason), "{body}");
        }

        // Without keys the server does not start, and the error names the address and cause.
        let unreachable = signed_by("http://127.0.0.1:1/jwks".into());
        let error = CallerAuth::new("fixture".into(), Some(unreachable))
            .await
            .err()
            .unwrap();
        let error = format!("{error:#}");
        assert!(
            error.contains("http://127.0.0.1:1/jwks") && error.contains("refused"),
            "{error}"
        );
    }
}
