//! Regression tests for security fixes in chopin-auth.
//!
//! Key material comes from `tests/fixtures/` (test-only keys, see README there).

use chopin_auth::{
    AuthError, HasJti, JwksProvider, JwtManager, StandardClaims, TokenBlacklist, bearer_token,
    token_pair,
};
use serde::{Deserialize, Serialize};
use std::time::{SystemTime, UNIX_EPOCH};

const RSA_PRIVATE: &[u8] = include_bytes!("fixtures/test-only-rsa-private.pem");
const RSA_PUBLIC: &[u8] = include_bytes!("fixtures/test-only-rsa-public.pem");
const EC_PRIVATE: &[u8] = include_bytes!("fixtures/test-only-ec-private.pem");
const EC_PUBLIC: &[u8] = include_bytes!("fixtures/test-only-ec-public.pem");
const RSA_JWK_N: &str = include_str!("fixtures/test-only-rsa-jwk-n.txt");

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

#[derive(Debug, Serialize, Deserialize, PartialEq)]
struct Claims {
    sub: String,
    jti: String,
    exp: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    nbf: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    iss: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    aud: Option<String>,
}

impl HasJti for Claims {
    fn jti(&self) -> Option<&str> {
        Some(&self.jti)
    }
}

fn claims(jti: &str) -> Claims {
    Claims {
        sub: "user-1".into(),
        jti: jti.into(),
        exp: now() + 600,
        nbf: None,
        iss: None,
        aud: None,
    }
}

// ── Asymmetric signing ──────────────────────────────────────────────────────

#[test]
fn rs256_and_es256_managers_can_sign() {
    // Previously `encode` always used an HS256 header → InvalidAlgorithm.
    let rsa = JwtManager::from_rsa_pem(RSA_PRIVATE, RSA_PUBLIC).unwrap();
    let token = rsa.encode(&claims("a")).expect("RS256 encode");
    assert_eq!(rsa.decode::<Claims>(&token).unwrap(), claims("a"));

    let ec = JwtManager::from_ec_pem(EC_PRIVATE, EC_PUBLIC).unwrap();
    let token = ec.encode(&claims("b")).expect("ES256 encode");
    assert_eq!(ec.decode::<Claims>(&token).unwrap(), claims("b"));

    // A verify-only manager accepts the other's tokens but cannot sign.
    let verifier = JwtManager::from_ec_public_pem(EC_PUBLIC).unwrap();
    assert!(verifier.decode::<Claims>(&token).is_ok());
    assert!(matches!(
        verifier.encode(&claims("c")),
        Err(AuthError::EncodingKeyMissing)
    ));
}

#[test]
fn algorithm_confusion_is_still_rejected() {
    let rsa = JwtManager::from_rsa_pem(RSA_PRIVATE, RSA_PUBLIC).unwrap();
    // HS256 token "signed" with the RSA public key as the HMAC secret.
    let forged = JwtManager::new(RSA_PUBLIC).encode(&claims("x")).unwrap();
    assert!(rsa.decode::<Claims>(&forged).is_err());
}

// ── nbf / iss / aud ─────────────────────────────────────────────────────────

#[test]
fn future_nbf_is_rejected() {
    let m = JwtManager::new(b"secret-secret-secret-secret-1234");
    let mut c = claims("n");
    c.nbf = Some(now() + 3600);
    let token = m.encode(&c).unwrap();
    assert!(matches!(
        m.decode::<Claims>(&token),
        Err(AuthError::InvalidToken(_))
    ));
}

#[test]
fn issuer_and_audience_can_be_required() {
    let key = b"secret-secret-secret-secret-1234";
    let signer = JwtManager::new(key);
    let mut c = claims("i");
    c.iss = Some("https://idp.example".into());
    c.aud = Some("api://orders".into());
    let token = signer.encode(&c).unwrap();

    let strict = JwtManager::new(key)
        .with_issuer(&["https://idp.example"])
        .with_audience(&["api://orders"]);
    assert!(strict.decode::<Claims>(&token).is_ok());

    let wrong_aud = JwtManager::new(key)
        .with_issuer(&["https://idp.example"])
        .with_audience(&["api://billing"]);
    assert!(wrong_aud.decode::<Claims>(&token).is_err());

    let wrong_iss = JwtManager::new(key)
        .with_issuer(&["https://evil.example"])
        .with_audience(&["api://orders"]);
    assert!(wrong_iss.decode::<Claims>(&token).is_err());
}

// ── Refresh vs access tokens ────────────────────────────────────────────────

#[test]
fn refresh_token_cannot_be_used_as_access_token() {
    let m = JwtManager::new(b"secret-secret-secret-secret-1234");
    let pair = token_pair(&m, &claims("access"), &claims("refresh"), 600).unwrap();

    assert!(m.decode::<Claims>(&pair.access_token).is_ok());
    assert!(matches!(
        m.decode::<Claims>(&pair.refresh_token),
        Err(AuthError::InvalidToken(_))
    ));

    assert_eq!(
        m.decode_refresh::<Claims>(&pair.refresh_token).unwrap().jti,
        "refresh"
    );
    assert!(m.decode_refresh::<Claims>(&pair.access_token).is_err());
}

// ── Revocation ──────────────────────────────────────────────────────────────

#[test]
fn revoked_token_stays_revoked_during_exp_leeway() {
    // Token expired 10 s ago: still inside the 60 s leeway, so the signature
    // check accepts it — the blacklist entry must still apply.
    let bl = TokenBlacklist::new();
    let m = JwtManager::new(b"secret-secret-secret-secret-1234").with_blacklist(bl.clone());
    let mut c = claims("revoked-in-leeway");
    c.exp = now() - 10;
    let token = m.encode(&c).unwrap();
    assert!(m.decode::<Claims>(&token).is_ok(), "within leeway");

    bl.revoke(c.jti.clone(), Some(c.exp));
    bl.cleanup(); // must not drop the entry yet
    assert!(matches!(
        m.decode::<Claims>(&token),
        Err(AuthError::Revoked)
    ));
}

#[test]
fn jti_is_random_and_unique() {
    let a = StandardClaims::<()>::new("u", 60, None, None);
    let b = StandardClaims::<()>::new("u", 60, None, None);
    assert_ne!(a.jti, b.jti);
    assert_eq!(a.jti.len(), 32, "128-bit hex");
    assert!(a.jti.bytes().all(|c| c.is_ascii_hexdigit()));
}

// ── Authorization header parsing ────────────────────────────────────────────

#[test]
fn bearer_scheme_is_case_insensitive() {
    assert_eq!(bearer_token("Bearer abc"), Some("abc"));
    assert_eq!(bearer_token("bearer abc"), Some("abc"));
    assert_eq!(bearer_token("BEARER   abc  "), Some("abc"));
    assert_eq!(bearer_token("Basic abc"), None);
    assert_eq!(bearer_token("Bearer"), None);
    assert_eq!(bearer_token("Bearer "), None);
    assert_eq!(bearer_token("Bearer a b"), None);
}

// ── JWKS ────────────────────────────────────────────────────────────────────

fn jwks() -> JwksProvider {
    let json = format!(
        r#"{{"keys":[{{"kty":"RSA","use":"sig","alg":"RS256","n":"{}","e":"AQAB"}}]}}"#,
        RSA_JWK_N.trim()
    );
    JwksProvider::from_json(&json).unwrap()
}

#[test]
fn jwks_can_require_issuer_and_audience() {
    let signer = JwtManager::from_rsa_pem(RSA_PRIVATE, RSA_PUBLIC).unwrap();
    let mut c = claims("j");
    c.iss = Some("https://idp.example".into());
    c.aud = Some("api://orders".into());
    let token = signer.encode(&c).unwrap();

    // Previously impossible to configure: tokens with `aud` always failed.
    let strict = jwks()
        .with_issuer(&["https://idp.example"])
        .with_audience(&["api://orders"]);
    assert_eq!(strict.decode::<Claims>(&token).unwrap(), c);

    // A token minted for another audience/issuer by the same IdP is refused.
    let other = jwks()
        .with_issuer(&["https://idp.example"])
        .with_audience(&["api://billing"]);
    assert!(other.decode::<Claims>(&token).is_err());
    let other = jwks()
        .with_issuer(&["https://other.example"])
        .with_audience(&["api://orders"]);
    assert!(other.decode::<Claims>(&token).is_err());
}

#[test]
fn jwks_checks_blacklist() {
    let signer = JwtManager::from_rsa_pem(RSA_PRIVATE, RSA_PUBLIC).unwrap();
    let c = claims("jwks-revoked");
    let token = signer.encode(&c).unwrap();
    let bl = TokenBlacklist::new();
    let provider = jwks().with_blacklist(bl.clone());
    assert!(provider.decode::<Claims>(&token).is_ok());
    bl.revoke(c.jti.clone(), Some(c.exp));
    assert!(matches!(
        provider.decode::<Claims>(&token),
        Err(AuthError::Revoked)
    ));
}

#[test]
fn jwks_non_ascii_header_does_not_panic() {
    assert!(jwks().decode::<Claims>("é.e30.sig").is_err());
}
