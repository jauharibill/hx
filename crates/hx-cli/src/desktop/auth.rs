//! Per-launch token check. The token travels as `Authorization: Bearer`
//! (fetch) or `?token=` (the index page and `EventSource`, which cannot set
//! headers). Request URIs are never logged: they may carry the token.

use axum::http::{header, HeaderMap, Uri};

/// A fresh 32-hex-digit token, kept in memory only.
pub fn new_token() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

/// Compare without stopping at the first differing byte.
pub fn eq_ct(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn query_token(uri: &Uri) -> Option<&str> {
    uri.query()?.split('&').find_map(|kv| kv.strip_prefix("token="))
}

fn bearer(headers: &HeaderMap) -> Option<&str> {
    headers.get(header::AUTHORIZATION)?.to_str().ok()?.strip_prefix("Bearer ")
}

pub fn authorized(token: &str, headers: &HeaderMap, uri: &Uri) -> bool {
    let given = bearer(headers).or_else(|| query_token(uri));
    given.is_some_and(|g| eq_ct(g.trim().as_bytes(), token.as_bytes()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn constant_time_compare() {
        assert!(eq_ct(b"abc", b"abc"));
        assert!(!eq_ct(b"abc", b"abd"));
        assert!(!eq_ct(b"abc", b"ab"));
    }

    #[test]
    fn bearer_or_query() {
        let mut h = HeaderMap::new();
        let plain: Uri = "/api/state".parse().unwrap();
        assert!(!authorized("t0k", &h, &plain));
        assert!(authorized("t0k", &h, &"/?a=1&token=t0k".parse().unwrap()));
        assert!(!authorized("t0k", &h, &"/?token=t0".parse().unwrap()));
        h.insert(header::AUTHORIZATION, "Bearer t0k".parse().unwrap());
        assert!(authorized("t0k", &h, &plain));
        h.insert(header::AUTHORIZATION, "Bearer nope".parse().unwrap());
        assert!(!authorized("t0k", &h, &plain));
    }
}
