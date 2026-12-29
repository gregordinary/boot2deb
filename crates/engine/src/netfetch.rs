//! Bounded HTTP(S) fetch — the size-capped, redirect-bounded GET shared by
//! the `extra_debs`, .NET and `patch import` fetchers.
//!
//! The callers pull bytes from an operator- or lock-supplied URL. An unbounded read is
//! therefore a memory- or disk-exhaustion vector, and an unpinned redirect chain is a
//! transport-trust gap. This module centralizes the network policy so every fetcher gets
//! the same guarantees:
//!
//! - **Size cap.** The body is read through a `take(max + 1)` limiter and refused if
//!   it would exceed `max_bytes`. A hostile or misconfigured server therefore cannot
//!   force an arbitrarily large allocation or file.
//! - **Scheme allowlist.** Only `http://` and `https://` are accepted. A redirect to
//!   any other scheme is refused.
//! - **No TLS downgrade.** A fetch that starts at an `https` URL stays on `https`. The
//!   client checks every hop, and refuses a redirect to `http` before it connects — a
//!   MITM cannot strip TLS by redirecting.
//! - **Bounded redirects.** At most `MAX_REDIRECTS` hops before giving up.
//! - **Direct connections.** Proxy variables in the environment are not read. The
//!   fetch connects to the host in its URL.
//! - **The resource's own bytes.** Every request asks for `Accept-Encoding: identity`,
//!   and a response that applies a content coding anyway is refused. A body a server
//!   or CDN compressed on the way out is a different byte sequence from the resource.
//!   It would fail the digest the resource is pinned by.
//!
//! Integrity of a fetched file still comes from its pinned digest. This
//! is the transport-hardening layer beneath that pin.

use crate::blobs::{for_each_chunk, CopyError};
use std::io::{Read, Write};
use std::time::Duration;

/// Maximum redirect hops followed before the fetch is abandoned.
pub(crate) const MAX_REDIRECTS: u32 = 5;

/// How long one connection attempt may take, TLS handshake included, before the fetch
/// fails. The archive transport applies it to the sandbox library's own client as well
/// ([`ArchiveFetch`](crate::archfetch::ArchiveFetch)), so an unreachable host fails every
/// fetch on one clock rather than on the kernel's SYN-retry span.
pub(crate) const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);

/// The configuration every `ureq` agent in this crate starts from: a bounded connect,
/// no proxy, and a request for the resource's own bytes.
///
/// ureq reads `ALL_PROXY`, `HTTPS_PROXY` and `HTTP_PROXY` from the environment unless a
/// proxy is set explicitly, so `None` is what keeps these agents connecting directly, as
/// the sandbox library's own client beside them in
/// [`ArchiveFetch`](crate::archfetch::ArchiveFetch) does. That client also asks for
/// `Accept-Encoding: identity`, and so do these: ureq is built without a decoder, so
/// identity is the one coding a body can be read in. [`content_coding`] detects a
/// response that applies one regardless. TLS is ureq's default for the `rustls`
/// feature: rustls, verifying against the bundled webpki roots and never the host's
/// certificate store.
pub(crate) fn agent_config() -> ureq::config::ConfigBuilder<ureq::typestate::AgentScope> {
    ureq::Agent::config_builder()
        .timeout_connect(Some(CONNECT_TIMEOUT))
        .proxy(None)
        .accept_encoding("identity")
}

/// The content coding `response` applies to its body, if any but `identity`.
///
/// A body under a coding is not the resource's bytes, however faithfully it decodes,
/// and no agent here decodes one. A response naming one is therefore refused rather
/// than handed on to fail a digest further along with a less useful message.
pub(crate) fn content_coding<B>(response: &ureq::http::Response<B>) -> Option<String> {
    let coding = response
        .headers()
        .get(ureq::http::header::CONTENT_ENCODING)?;
    let coding = String::from_utf8_lossy(coding.as_bytes())
        .trim()
        .to_string();
    (!coding.is_empty() && !coding.eq_ignore_ascii_case("identity")).then_some(coding)
}

/// A bounded-fetch failure. Callers map the message into their own typed error
/// ([`ExtraDebFetch`](crate::error::EngineError::ExtraDebFetch) /
/// [`PatchImportFetch`](crate::error::EngineError::PatchImportFetch)).
#[derive(Debug)]
pub struct FetchError(pub String);

/// GET `url` over HTTP(S) under the module's policy and return the body, for one small
/// enough to hold in memory. [`fetch_to`] streams a larger one.
///
/// # Errors
///
/// As [`fetch_to`].
pub fn fetch_bounded(url: &str, max_bytes: u64, timeout: Duration) -> Result<Vec<u8>, FetchError> {
    let mut body = Vec::new();
    fetch_to(url, &mut body, max_bytes, timeout)?;
    Ok(body)
}

/// GET `url` over HTTP(S) under the module's policy, writing the body to `sink` as it
/// arrives. `timeout` bounds the whole fetch, redirects and body included.
///
/// # Errors
///
/// [`FetchError`] on any of these, with `sink` left holding whatever had arrived:
///
/// - A body larger than `max_bytes`.
/// - A non-HTTP(S) scheme, in `url` or in a redirect.
/// - A TLS downgrade.
/// - More than `MAX_REDIRECTS` hops.
/// - A failed status or connection, a body under a content coding, or a failed write.
pub fn fetch_to(
    url: &str,
    mut sink: impl Write,
    max_bytes: u64,
    timeout: Duration,
) -> Result<(), FetchError> {
    require_http(url)?;
    let agent: ureq::Agent = agent_config()
        .https_only(is_https(url))
        .max_redirects(MAX_REDIRECTS)
        .timeout_global(Some(timeout))
        .build()
        .into();
    // ureq returns Err for a status of 400 and up, and follows a redirect itself.
    let resp = agent.get(url).call().map_err(|e| {
        FetchError(match e {
            // The request itself is `https://`, so only a redirect can reach this.
            ureq::Error::RequireHttpsOnly(target) => {
                format!("{url}: refusing the redirect to {target}, which drops TLS")
            }
            e => format!("{url}: {e}"),
        })
    })?;
    if let Some(coding) = content_coding(&resp) {
        return Err(FetchError(format!(
            "{url}: the response applies content coding `{coding}`, so its body is not the \
             resource"
        )));
    }
    // The body reader is unbounded, so the cap is this `take`, not a limit of the client's.
    let body = resp
        .into_body()
        .into_reader()
        .take(max_bytes.saturating_add(1));
    let read = for_each_chunk(body, |chunk| sink.write_all(chunk)).map_err(|e| {
        FetchError(match e {
            CopyError::Read(e) => format!("reading response body: {e}"),
            CopyError::Write(e) => format!("writing the response body: {e}"),
        })
    })?;
    if read > max_bytes {
        return Err(FetchError(format!(
            "response body exceeds the {max_bytes}-byte cap"
        )));
    }
    Ok(())
}

/// Whether `url`'s scheme is `https`.
fn is_https(url: &str) -> bool {
    url.starts_with("https://")
}

/// Refuse a URL whose scheme is not `http`/`https` — nothing else is a valid fetch
/// source. ureq holds a redirect to the same two.
fn require_http(url: &str) -> Result<(), FetchError> {
    if is_https(url) || url.starts_with("http://") {
        Ok(())
    } else {
        Err(FetchError(format!("refusing non-HTTP(S) URL: {url}")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::serve_once;

    /// Whether `request` asks for the resource's own bytes. Header names are
    /// case-insensitive, and ureq writes them in lower case.
    fn asks_for_identity(request: &str) -> bool {
        request
            .lines()
            .any(|line| line.eq_ignore_ascii_case("accept-encoding: identity"))
    }

    #[test]
    fn asks_for_the_resources_own_bytes() {
        let (url, handle) = serve_once("200 OK", "", b"plain".to_vec());
        fetch_bounded(&url, 1024, Duration::from_secs(5)).unwrap();
        let request = handle.join().unwrap();
        assert!(asks_for_identity(&request), "{request}");
    }

    #[test]
    fn refuses_a_content_coded_body() {
        let (url, handle) = serve_once(
            "200 OK",
            "Content-Encoding: gzip\r\n",
            b"\x1f\x8b-not-the-resource".to_vec(),
        );
        let err = fetch_bounded(&url, 1024, Duration::from_secs(5)).unwrap_err();
        handle.join().unwrap();
        assert!(err.0.contains("content coding `gzip`"), "{}", err.0);
    }

    #[test]
    fn an_identity_coding_is_the_resource_itself() {
        let (url, handle) = serve_once(
            "200 OK",
            "Content-Encoding: Identity\r\n",
            b"plain".to_vec(),
        );
        let got = fetch_bounded(&url, 1024, Duration::from_secs(5)).unwrap();
        handle.join().unwrap();
        assert_eq!(got, b"plain");
    }

    #[test]
    fn fetches_a_small_body() {
        let body = b"hello-bytes".to_vec();
        let (url, handle) = serve_once("200 OK", "", body.clone());
        let got = fetch_bounded(&url, 1024, Duration::from_secs(5)).unwrap();
        handle.join().unwrap();
        assert_eq!(got, body);
    }

    #[test]
    fn refuses_a_body_over_the_cap() {
        let body = vec![b'x'; 4096];
        let (url, handle) = serve_once("200 OK", "", body);
        // Cap below the body size → refused rather than allocated.
        let err = fetch_bounded(&url, 1024, Duration::from_secs(5)).unwrap_err();
        handle.join().unwrap();
        assert!(err.0.contains("exceeds the 1024-byte cap"), "{}", err.0);
    }

    #[test]
    fn refuses_non_http_scheme() {
        let err = fetch_bounded("file:///etc/passwd", 1024, Duration::from_secs(5)).unwrap_err();
        assert!(err.0.contains("non-HTTP(S)"), "{}", err.0);
    }

    #[test]
    fn follows_a_redirect_to_the_final_body() {
        // First server 302s to the second, which serves the body.
        let body = b"final".to_vec();
        let (target, h2) = serve_once("200 OK", "", body.clone());
        let loc = format!("Location: {target}\r\n");
        let (start, h1) = serve_once("302 Found", &loc, Vec::new());
        let got = fetch_bounded(&start, 1024, Duration::from_secs(5)).unwrap();
        h1.join().unwrap();
        h2.join().unwrap();
        assert_eq!(got, body);
    }

    /// A relative target resolves against the URL that redirected.
    #[test]
    fn follows_a_relative_redirect() {
        let (start, server) = crate::test_support::serve(vec![
            ("302 Found", "Location: ../pool/x.deb?v=1\r\n", Vec::new()),
            ("200 OK", "", b"final".to_vec()),
        ]);
        let got = fetch_bounded(&format!("{start}/a/b/c"), 1024, Duration::from_secs(5));
        let requests = server.join().unwrap();
        assert_eq!(got.unwrap(), b"final");
        assert!(
            requests[1].starts_with("GET /thing/a/pool/x.deb?v=1 "),
            "{}",
            requests[1]
        );
    }

    /// A chain longer than the bound, and a redirect to a scheme that is not HTTP, both
    /// fail the fetch.
    #[test]
    fn refuses_an_endless_chain_and_another_scheme() {
        let hop = ("302 Found", "Location: /again\r\n", Vec::new());
        let (start, server) = crate::test_support::serve(vec![hop; MAX_REDIRECTS as usize + 1]);
        let err = fetch_bounded(&start, 1024, Duration::from_secs(5)).unwrap_err();
        assert_eq!(server.join().unwrap().len(), MAX_REDIRECTS as usize + 1);
        assert!(err.0.contains("redirect"), "{}", err.0);

        for target in ["file:///etc/hostname", "ftp://127.0.0.1/x"] {
            let loc = format!("Location: {target}\r\n");
            let (start, server) = serve_once("302 Found", &loc, Vec::new());
            let got = fetch_bounded(&start, 1024, Duration::from_secs(5));
            server.join().unwrap();
            assert!(got.is_err(), "{target}");
        }
    }

    /// The agent of a fetch that starts on `https` refuses a plain URL. The client applies
    /// the rule to each hop of a chain, so a direct request shows the refusal.
    #[test]
    fn a_fetch_that_starts_on_tls_refuses_a_plain_hop() {
        assert!(is_https("https://a/x"));
        assert!(!is_https("http://a/x"));
        let agent: ureq::Agent = agent_config().https_only(true).build().into();
        let err = agent.get("http://127.0.0.1:1/x").call().unwrap_err();
        assert!(matches!(err, ureq::Error::RequireHttpsOnly(_)), "{err}");
    }
}
