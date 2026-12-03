use std::time::Duration;

use axum::extract::{Request, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use subtle::ConstantTimeEq;

use crate::server::AppState;

pub const COOKIE_NAME: &str = "beam_session";
// A Secure cookie must use a different name so an HTTP session can still be set.
const HTTPS_COOKIE_NAME: &str = "__Secure-beam_session";

fn cookie_name(secure: bool) -> &'static str {
    if secure {
        HTTPS_COOKIE_NAME
    } else {
        COOKIE_NAME
    }
}

/// Constant-time token comparison. Only the length can leak, and that is public anyway.
pub fn tokens_match(expected: &str, provided: &str) -> bool {
    expected.as_bytes().ct_eq(provided.as_bytes()).into()
}

/// True if a session cookie for this transport carries the current token.
/// Checks all of them because a browser may still hold one from an older run.
pub fn has_valid_cookie(headers: &HeaderMap, token: &str, secure: bool) -> bool {
    let expected_name = cookie_name(secure);
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .filter_map(|pair| pair.trim().split_once('='))
        .filter(|(name, _)| *name == expected_name)
        .any(|(_, value)| tokens_match(token, value))
}

/// `max_age` is the session length (`--session`). Without a `Max-Age` the
/// cookie would only last for the browser session, and Android often
/// closes Chrome in the background, so the phone was asked to scan again
/// after just switching apps. The cookie stops working sooner if Beam
/// starts with a new key.
pub fn session_cookie(token: &str, max_age: Duration, secure: bool) -> String {
    let name = cookie_name(secure);
    let secure = if secure { "; Secure" } else { "" };
    format!(
        "{name}={token}; Path=/; Max-Age={}; HttpOnly; SameSite=Strict{secure}",
        max_age.as_secs()
    )
}

pub const UNAUTHORIZED_TEXT: &str = "Not connected. Scan the QR code shown on the PC again.";

/// Runs on every route. `/` is let through because its handler does the token
/// exchange itself and serves a friendly HTML page on failure.
pub async fn require_auth(State(state): State<AppState>, req: Request, next: Next) -> Response {
    if req.uri().path() == "/"
        || has_valid_cookie(req.headers(), &state.token, state.secure_cookies)
    {
        return next.run(req).await;
    }
    (StatusCode::UNAUTHORIZED, UNAUTHORIZED_TEXT).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    fn headers(cookies: &[&str]) -> HeaderMap {
        let mut h = HeaderMap::new();
        for c in cookies {
            h.append(header::COOKIE, HeaderValue::from_str(c).unwrap());
        }
        h
    }

    #[test]
    fn match_is_exact() {
        assert!(tokens_match("abc123", "abc123"));
        assert!(!tokens_match("abc123", "abc124"));
        assert!(!tokens_match("abc123", "abc12"));
        assert!(!tokens_match("abc123", ""));
    }

    #[test]
    fn finds_cookie_among_others() {
        let h = headers(&["theme=dark; beam_session=tok; other=1"]);
        assert!(has_valid_cookie(&h, "tok", false));
    }

    #[test]
    fn accepts_when_one_of_several_matches() {
        let h = headers(&["beam_session=old", "beam_session=tok"]);
        assert!(has_valid_cookie(&h, "tok", false));
    }

    #[test]
    fn rejects_missing_wrong_or_misnamed() {
        for cookies in [
            &[][..],
            &["beam_session=nope"],
            &["xbeam_session=tok"],
            &["beam_session="],
        ] {
            assert!(!has_valid_cookie(&headers(cookies), "tok", false));
        }
    }

    #[test]
    fn selects_the_cookie_for_the_current_transport() {
        let h = headers(&["__Secure-beam_session=tls-token; beam_session=plain-token"]);
        assert!(has_valid_cookie(&h, "tls-token", true));
        assert!(has_valid_cookie(&h, "plain-token", false));
        assert!(!has_valid_cookie(&h, "tls-token", false));
        assert!(!has_valid_cookie(&h, "plain-token", true));
    }

    #[test]
    fn cookie_attributes() {
        let max_age = Duration::from_secs(1800);
        let attributes = "Path=/; Max-Age=1800; HttpOnly; SameSite=Strict";
        assert_eq!(
            session_cookie("tok", max_age, false),
            format!("beam_session=tok; {attributes}")
        );
        assert_eq!(
            session_cookie("tok", max_age, true),
            format!("__Secure-beam_session=tok; {attributes}; Secure")
        );
    }
}
