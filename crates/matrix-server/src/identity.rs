//! Caller check for the agentgateway endpoint: the shared bearer, or a token
//! that a gateway signs for one caller and this server.

use crate::files::s3::{Storage, Subject};
use anyhow::{Context as _, bail, ensure};
use axum::{
    extract::{Request, State},
    http::{HeaderMap, StatusCode},
    middleware::Next,
    response::{IntoResponse, Response},
};
use jsonwebtoken::{
    Algorithm, AlgorithmFamily, DecodingKey, Validation, decode, decode_header, jwk::JwkSet,
};
use serde::Deserialize;
use std::{sync::Arc, time::Duration};
use subtle::ConstantTimeEq;
use tokio::{sync::Mutex, time::Instant};

const CACHE_TTL: Duration = Duration::from_mins(1);
/// A failed refresh is retried after this delay, with or without known keys.
const RETRY_AFTER_FAILURE: Duration = Duration::from_secs(5);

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
    user: String,
    /// The calling program, which only a signed token names.
    program: Option<String>,
}

impl CallerAuth {
    /// Accept the shared bearer, and signed tokens when they are configured.
    pub fn new(bearer: String, signed: Option<SignedTokenSettings>) -> reqwest::Result<Self> {
        Ok(Self {
            bearer,
            verifier: signed.map(TokenVerifier::new).transpose()?,
        })
    }

    /// Name the caller, or say why it is refused.
    async fn identify(&self, headers: &HeaderMap) -> anyhow::Result<Caller> {
        let token = single(headers, "authorization")?
            .and_then(|value| value.strip_prefix("Bearer "))
            .context("the Authorization header carries no bearer token")?;
        if token.as_bytes().ct_eq(self.bearer.as_bytes()).into() {
            // The gateway that holds the shared bearer names the user. A caller
            // without a gateway has only the bearer.
            let user = single(headers, "x-forwarded-user")?.unwrap_or("shared-key");
            ensure!(!user.trim().is_empty(), "X-Forwarded-User is empty");
            return Ok(Caller {
                user: user.into(),
                program: None,
            });
        }
        let verifier = self
            .verifier
            .as_ref()
            .context("the bearer is not the shared key")?;
        let claims = verifier
            .verify(token)
            .await
            .context("the bearer is neither the shared key nor a valid signed token")?;
        Ok(Caller {
            user: claims.sub,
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
    match storage.auth.identify(request.headers()).await {
        Ok(caller) => {
            tracing::info!(user = %caller.user, program = caller.program, "caller");
            request.extensions_mut().insert(Subject::new(&caller.user));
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

#[derive(Clone)]
struct TokenVerifier {
    settings: SignedTokenSettings,
    client: reqwest::Client,
    cache: Arc<Mutex<Option<CachedKeys>>>,
}

struct CachedKeys {
    /// The last successfully fetched key set, used until the next one.
    keys: Option<JwkSet>,
    /// Why the last fetch failed, told to callers while there are no keys.
    failure: String,
    /// The key service is not contacted again before this time.
    next_refresh: Instant,
}

impl TokenVerifier {
    fn new(settings: SignedTokenSettings) -> reqwest::Result<Self> {
        Ok(Self {
            settings,
            client: reqwest::Client::builder()
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .timeout(Duration::from_secs(5))
                .build()?,
            cache: Arc::new(Mutex::new(None)),
        })
    }

    /// Return the claims of a valid token, or the reason to refuse one that is
    /// not RS256 from a published RSA key with the configured issuer, audience
    /// and outermost actor, or that has expired.
    async fn verify(&self, token: &str) -> anyhow::Result<Claims> {
        let header = decode_header(token)?;
        ensure!(header.alg == Algorithm::RS256, "the algorithm is not RS256");
        let kid = header.kid.context("the token names no key")?;
        let keys = self.keys().await?;
        let key = DecodingKey::from_jwk(keys.find(&kid).context("unknown signing key")?)?;
        ensure!(
            key.family() == AlgorithmFamily::Rsa,
            "the signing key is not RSA"
        );
        let mut validation = Validation::new(Algorithm::RS256);
        validation.set_issuer(&[&self.settings.issuer]);
        validation.set_audience(&[&self.settings.audience]);
        validation.set_required_spec_claims(&["iss", "sub", "aud", "exp"]);
        validation.validate_nbf = true;
        validation.leeway = 30;
        let claims = decode::<Claims>(token, &key, &validation)?.claims;
        ensure!(claims.act.sub == self.settings.actor, "wrong actor");
        ensure!(!claims.sub.trim().is_empty(), "the token names no user");
        Ok(claims)
    }

    async fn keys(&self) -> anyhow::Result<JwkSet> {
        // Serialize refreshes and space out failed ones too. Unknown key IDs
        // and an unavailable key service cannot force unbounded requests to it.
        let mut cache = self.cache.lock().await;
        if cache
            .as_ref()
            .is_none_or(|cached| Instant::now() >= cached.next_refresh)
        {
            // Record the retry delay before fetching, so a caller that is
            // cancelled mid-fetch still spaces out the next attempt. Keep the
            // last good keys.
            let previous = cache.take().and_then(|cached| cached.keys);
            let cached = cache.insert(CachedKeys {
                keys: previous,
                failure: "the last fetch was interrupted".into(),
                next_refresh: Instant::now() + RETRY_AFTER_FAILURE,
            });
            let fetched = self.fetch_keys().await;
            let now = Instant::now();
            match fetched {
                Ok(keys) => {
                    cached.keys = Some(keys);
                    cached.next_refresh = now + CACHE_TTL;
                }
                // A slow failure waits the full delay from when it ended.
                Err(error) => {
                    cached.failure = format!("{:#}", anyhow::Error::from(error));
                    tracing::warn!("signing keys could not be fetched: {}", cached.failure);
                    cached.next_refresh = now + RETRY_AFTER_FAILURE;
                }
            }
        }
        let cached = cache.as_ref().context("no signing keys")?;
        cached
            .keys
            .clone()
            .with_context(|| format!("signing keys could not be fetched: {}", cached.failure))
    }

    async fn fetch_keys(&self) -> reqwest::Result<JwkSet> {
        let request = self.client.get(self.settings.jwks_url.clone());
        request.send().await?.error_for_status()?.json().await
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
        let jwks = json!({"keys":[{"kty":"RSA","alg":"RS256","use":"sig","kid":"test","n":SIGNING_MODULUS,"e":"AQAB"}]});
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let client = object_store::aws::AmazonS3Builder::new()
            .with_bucket_name("media")
            .build()
            .unwrap();
        let auth = CallerAuth::new(
            "fixture".into(),
            Some(SignedTokenSettings {
                issuer: "https://agw.test".into(),
                jwks_url: format!("{base}/jwks").parse().unwrap(),
                audience: "agw-display".into(),
                actor: "gateway".into(),
            }),
        )
        .unwrap();
        let storage = Storage::new(client, "media".into(), auth);
        let app = axum::Router::new()
            .route("/mcp/agw", axum::routing::post(|| async { "in" }))
            .layer(axum::middleware::from_fn_with_state(
                storage.clone(),
                authenticate,
            ))
            .route("/jwks", axum::routing::get(|| async { axum::Json(jwks) }));
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let identify = async |token: &str, user: Option<&str>| {
            let mut headers = HeaderMap::new();
            headers.insert("authorization", format!("Bearer {token}").parse().unwrap());
            if let Some(user) = user {
                headers.insert("x-forwarded-user", user.parse().unwrap());
            }
            let caller = storage.auth.identify(&headers).await.unwrap();
            (caller.user, caller.program)
        };
        assert_eq!(identify("fixture", None).await, ("shared-key".into(), None));
        assert_eq!(identify("fixture", Some("bob")).await, ("bob".into(), None));
        let signed = signed_token(json!({}));
        assert_eq!(
            identify(&signed, Some("bob")).await,
            ("alice".into(), Some("program".into()))
        );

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
            (signed_token(json!({"act":{"sub":"other"}})), "wrong actor"),
            (signed_token(json!({"exp":1})), "ExpiredSignature"),
            ("wrong".to_owned(), "InvalidToken"),
        ] {
            let (status, body) = post(&token).await;
            assert_eq!(status, 401);
            assert!(body.ends_with(reason), "{body}");
        }

        // Without any keys, every refusal names why they could not be fetched.
        let unreachable = CallerAuth::new(
            "fixture".into(),
            Some(SignedTokenSettings {
                issuer: "https://agw.test".into(),
                jwks_url: "http://127.0.0.1:1/jwks".parse().unwrap(),
                audience: "agw-display".into(),
                actor: "gateway".into(),
            }),
        )
        .unwrap();
        let mut headers = HeaderMap::new();
        headers.insert("authorization", format!("Bearer {signed}").parse().unwrap());
        for _ in 0..2 {
            let error = unreachable.identify(&headers).await.err().unwrap();
            assert!(format!("{error:#}").contains("refused"), "{error:#}");
        }
    }
}
