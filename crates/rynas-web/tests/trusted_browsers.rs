//! "Remember this browser" at a sign-in with TOTP, through the HTTP API: the cookie, the
//! password-only sign-in it allows, the lists and the revocations.

mod common;

use std::sync::Arc;

use axum::body::{Body, to_bytes};
use axum::http::{HeaderMap, Method, Request, StatusCode, header};
use common::{Creds, TestApp, app};
use rynas_api_types::{
    LoginRequest, Session, TotpEnrollment, TotpRequiredError, TrustRevoked, TrustedBrowsers, error_codes,
};
use rynas_auth::Clock;
use rynas_auth::totp::code_at;
use rynas_web::hardware::NoProvider;
use serde_json::json;
use tower::ServiceExt;

const FIREFOX: &str = "Mozilla/5.0 (X11; Linux x86_64; rv:146.0) Gecko/20100101 Firefox/146.0";

struct Answer {
    status: StatusCode,
    headers: HeaderMap,
    body: Vec<u8>,
}

impl Answer {
    fn json<T: serde::de::DeserializeOwned>(&self) -> T {
        serde_json::from_slice(&self.body).unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(&self.body)))
    }
    /// The `Set-Cookie` header of the cookie `name`.
    fn set_cookie(&self, name: &str) -> Option<String> {
        self.headers
            .get_all(header::SET_COOKIE)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .find(|v| v.starts_with(&format!("{name}=")))
            .map(str::to_string)
    }
}

/// A request with the cookies the browser holds (session and remembered browser).
async fn call(app: &TestApp, method: Method, uri: &str, session: Option<&Creds>, trust: Option<&str>, body: Option<serde_json::Value>) -> Answer {
    let mut cookies = Vec::new();
    if let Some(c) = session.and_then(|c| c.cookie.as_ref()) {
        cookies.push(format!("rynas_session={c}"));
    }
    if let Some(t) = trust {
        cookies.push(format!("rynas_trust={t}"));
    }
    let mut b = Request::builder().method(method).uri(uri).header(header::USER_AGENT, FIREFOX);
    if !cookies.is_empty() {
        b = b.header(header::COOKIE, cookies.join("; "));
    }
    if let Some(t) = session.and_then(|c| c.csrf.as_ref()) {
        b = b.header("x-csrf-token", t);
    }
    let req = match body {
        Some(v) => b.header(header::CONTENT_TYPE, "application/json").body(Body::from(v.to_string())),
        None => b.body(Body::empty()),
    }
    .unwrap();
    let r = app.router.clone().oneshot(req).await.unwrap();
    let (parts, body) = r.into_parts();
    Answer {
        status: parts.status,
        headers: parts.headers,
        body: to_bytes(body, 1 << 24).await.unwrap().to_vec(),
    }
}

async fn sign_in(app: &TestApp, code: Option<String>, remember: bool, trust: Option<&str>) -> Answer {
    let req = LoginRequest {
        username: "admin".into(),
        password: "admin-pw".into(),
        totp: code,
        remember,
    };
    call(app, Method::POST, "/api/v1/auth/login", None, trust, Some(serde_json::to_value(req).unwrap())).await
}

fn creds(a: &Answer) -> Creds {
    let v = a.set_cookie("rynas_session").expect("session cookie");
    let token = v.split(';').next().unwrap().trim_start_matches("rynas_session=").to_string();
    Creds {
        cookie: Some(token),
        csrf: Some(a.json::<Session>().csrf_token),
    }
}

/// The token of a remembered-browser cookie.
fn trust_token(set_cookie: &str) -> String {
    set_cookie.split(';').next().unwrap().trim_start_matches("rynas_trust=").to_string()
}

/// admin with TOTP on; returns the secret.
async fn with_totp(app: &TestApp) -> String {
    let c = app.login().await;
    let e: TotpEnrollment = app.send(Method::POST, "/api/v1/auth/totp/enroll", &c, None).await.json();
    let code = code_at(&e.secret, app.clock.now_ms() / 1000).unwrap();
    let r = app.send(Method::POST, "/api/v1/auth/totp/confirm", &c, Some(json!({ "code": code }))).await;
    assert_eq!(r.status, StatusCode::OK);
    e.secret
}

/// A fresh code (the clock moves a step: each code is accepted once).
fn code(app: &TestApp, secret: &str) -> Option<String> {
    app.clock.advance_ms(30_000);
    code_at(secret, app.clock.now_ms() / 1000)
}

#[tokio::test]
async fn a_remembered_browser_signs_in_with_the_password_alone_until_revoked() {
    let app = app(Arc::new(NoProvider));
    let secret = with_totp(&app).await;

    // the code step says how long the browser may be remembered
    let r = sign_in(&app, None, false, None).await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);
    let e: TotpRequiredError = r.json();
    assert_eq!((e.error.code.as_str(), e.remember_days), (error_codes::TOTP_REQUIRED, 30));

    // without the box: no cookie
    let r = sign_in(&app, code(&app, &secret), false, None).await;
    assert_eq!(r.status, StatusCode::OK);
    assert!(r.set_cookie("rynas_trust").is_none());

    // with it: its own cookie, limited to the sign-in routes
    let r = sign_in(&app, code(&app, &secret), true, None).await;
    assert_eq!(r.status, StatusCode::OK);
    let set = r.set_cookie("rynas_trust").expect("trust cookie");
    for part in ["Path=/api/v1/auth", "HttpOnly", "SameSite=Strict", "Max-Age=2592000"] {
        assert!(set.contains(part), "{set}");
    }
    assert!(r.set_cookie("rynas_session").is_some());
    let token = trust_token(&set);

    // the password alone from this browser; never a wrong one
    let r = sign_in(&app, None, false, Some(&token)).await;
    assert_eq!(r.status, StatusCode::OK, "{}", String::from_utf8_lossy(&r.body));
    assert!(r.json::<Session>().totp_enabled);
    let c = creds(&r);
    let bad = LoginRequest {
        username: "admin".into(),
        password: "nope".into(),
        ..Default::default()
    };
    let r = call(&app, Method::POST, "/api/v1/auth/login", None, Some(&token), Some(serde_json::to_value(bad).unwrap())).await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);

    // re-authentication still wants the code
    let r = call(&app, Method::POST, "/api/v1/auth/reauth", Some(&c), Some(&token), Some(json!({"password": "admin-pw"}))).await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);

    // the user's list marks this browser; the administrator's view of the user has it too
    let l: TrustedBrowsers = call(&app, Method::GET, "/api/v1/auth/trusted-browsers", Some(&c), Some(&token), None).await.json();
    assert_eq!((l.remember_days, l.browsers.len()), (30, 1));
    let b = &l.browsers[0];
    assert!(b.current);
    assert_eq!((b.browser.as_str(), b.os.as_str()), ("Firefox 146", "Linux"));
    let l: TrustedBrowsers = call(&app, Method::GET, "/api/v1/users/admin/trusted-browsers", Some(&c), None, None).await.json();
    assert_eq!(l.browsers.len(), 1);
    assert!(!l.browsers[0].current);

    // revoked: the code again
    let uri = format!("/api/v1/auth/trusted-browsers/{}", b.id);
    let r = call(&app, Method::DELETE, &uri, Some(&c), None, None).await;
    assert_eq!(r.json::<TrustRevoked>().revoked, 1);
    let r = call(&app, Method::DELETE, &uri, Some(&c), None, None).await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
    let r = sign_in(&app, None, false, Some(&token)).await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);

    // remembered again, then all revoked by an administrator
    let r = sign_in(&app, code(&app, &secret), true, None).await;
    let token = trust_token(&r.set_cookie("rynas_trust").unwrap());
    let r = call(&app, Method::POST, "/api/v1/users/admin/trusted-browsers/revoke-all", Some(&c), None, None).await;
    assert_eq!(r.json::<TrustRevoked>().revoked, 1);
    assert_eq!(sign_in(&app, None, false, Some(&token)).await.status, StatusCode::UNAUTHORIZED);

    // own revoke-all; ids that cannot be one are 404
    let r = call(&app, Method::POST, "/api/v1/auth/trusted-browsers/revoke-all", Some(&c), None, None).await;
    assert_eq!(r.json::<TrustRevoked>().revoked, 0);
    let r = call(&app, Method::DELETE, "/api/v1/auth/trusted-browsers/..%2fx", Some(&c), None, None).await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
    // CSRF applies
    let no_csrf = Creds { csrf: None, ..c.clone() };
    let r = call(&app, Method::POST, "/api/v1/auth/trusted-browsers/revoke-all", Some(&no_csrf), None, None).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn turning_totp_off_forgets_the_browsers() {
    let app = app(Arc::new(NoProvider));
    let secret = with_totp(&app).await;
    let r = sign_in(&app, code(&app, &secret), true, None).await;
    let token = trust_token(&r.set_cookie("rynas_trust").unwrap());
    let c = creds(&r);
    let r = app
        .send(Method::POST, "/api/v1/auth/totp/disable", &c, Some(json!({ "code": code(&app, &secret).unwrap() })))
        .await;
    assert_eq!(r.status, StatusCode::NO_CONTENT);
    let l: TrustedBrowsers = call(&app, Method::GET, "/api/v1/auth/trusted-browsers", Some(&c), Some(&token), None).await.json();
    assert!(l.browsers.is_empty());
    // on again: the old cookie does not skip the new code
    let secret = with_totp(&app).await;
    let _ = secret;
    assert_eq!(sign_in(&app, None, false, Some(&token)).await.status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn an_account_without_totp_gets_no_cookie() {
    let app = app(Arc::new(NoProvider));
    let r = sign_in(&app, None, true, None).await;
    assert_eq!(r.status, StatusCode::OK);
    assert!(r.set_cookie("rynas_trust").is_none());
}
