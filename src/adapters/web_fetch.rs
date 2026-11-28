//! Unauthenticated retrieval of public text pages. Kept separate from the
//! provider clients, which have credentials, proxy settings and retry policy.

use std::net::IpAddr;
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use reqwest::header::{ACCEPT_ENCODING, CONTENT_ENCODING, CONTENT_TYPE};
use reqwest::{Client, Response, Url};
use tokio_util::sync::CancellationToken;

use crate::domain::errors::ToolError;
use crate::domain::models::ToolResult;

const MAX_BODY: usize = 64 * 1024;
const MAX_REDIRECTS: usize = 5;
const TIMEOUT: Duration = Duration::from_secs(15);

static CLIENT: LazyLock<Result<Client, reqwest::Error>> = LazyLock::new(|| {
    Client::builder()
        .no_proxy()
        .no_gzip()
        .no_brotli()
        .no_deflate()
        .no_zstd()
        .referer(false)
        .retry(reqwest::retry::never())
        .timeout(TIMEOUT)
        .redirect(reqwest::redirect::Policy::custom(
            |attempt| match validate_redirect(attempt.url(), attempt.previous()) {
                Ok(()) => attempt.follow(),
                Err(reason) => attempt.error(reason),
            },
        ))
        .dns_resolver(Arc::new(PublicDns))
        .build()
});

pub(super) async fn execute(
    input: &serde_json::Value,
    cancel: CancellationToken,
) -> Result<ToolResult, ToolError> {
    let url = input
        .get("url")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| ToolError::InvalidInput("WebFetch requires a URL".into()))?;
    let url = Url::parse(url)
        .map_err(|_| ToolError::InvalidInput("WebFetch requires an absolute URL".into()))?;
    validate_target(&url).map_err(|reason| ToolError::InvalidInput(reason.into()))?;
    let content = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(ToolError::Cancelled),
        result = tokio::time::timeout(TIMEOUT, fetch(url)) => {
            result.map_err(|_| ToolError::Timeout)??
        }
    };
    Ok(ToolResult {
        // Like the other id-less adapter paths, the dispatcher stamps the id.
        tool_use_id: String::new(),
        content,
        is_error: false,
        images: vec![],
    })
}

async fn fetch(url: Url) -> Result<String, ToolError> {
    let client = CLIENT.as_ref().map_err(|_| {
        ToolError::ExecutionFailed("WebFetch could not initialize its HTTP client".into())
    })?;
    // No restrictive Accept list: servers may label text oddly, and the
    // response allowlist below is the actual policy.
    let response = client
        .get(url)
        .header(ACCEPT_ENCODING, "identity")
        .send()
        .await
        .map_err(request_error)?;
    read_body(response).await
}

fn validate_redirect(url: &Url, previous: &[Url]) -> Result<(), &'static str> {
    validate_target(url)?;
    if previous.len() > MAX_REDIRECTS {
        Err("Too many WebFetch redirects")
    } else if url.scheme() == "http" && previous.last().is_some_and(|url| url.scheme() == "https") {
        Err("WebFetch cannot redirect from HTTPS to HTTP")
    } else {
        Ok(())
    }
}

fn validate_target(url: &Url) -> Result<(), &'static str> {
    let port = match url.scheme() {
        "http" => 80,
        "https" => 443,
        _ => return Err("WebFetch only supports HTTP and HTTPS"),
    };
    if url.port_or_known_default() != Some(port) {
        return Err("WebFetch only supports the default port for the URL scheme");
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err("WebFetch does not accept credentials in URLs");
    }
    let Some(url::Host::Domain(host)) = url.host() else {
        return Err("WebFetch requires a public DNS name, not an IP address");
    };
    let host = host.trim_end_matches('.');
    let (_, tld) = host
        .rsplit_once('.')
        .ok_or("WebFetch requires a public DNS name")?;
    if matches!(
        tld,
        "localhost" | "local" | "test" | "example" | "invalid" | "internal" | "onion"
    ) || host == "home.arpa"
        || host.ends_with(".home.arpa")
    {
        return Err("WebFetch requires a public DNS name");
    }
    Ok(())
}

struct PublicDns;

impl Resolve for PublicDns {
    fn resolve(&self, name: Name) -> Resolving {
        Box::pin(async move {
            // Avoid local DNS search suffixes. The returned addresses are the
            // connector's actual dial targets; there is no second lookup.
            let mut name = name.as_str().to_owned();
            if !name.ends_with('.') {
                name.push('.');
            }
            let mut addrs = tokio::net::lookup_host((name, 0))
                .await?
                .filter(|addr| is_public(addr.ip()))
                .peekable();
            if addrs.peek().is_none() {
                return Err(
                    std::io::Error::other("WebFetch found no public address for the host").into(),
                );
            }
            Ok(Box::new(addrs) as Addrs)
        })
    }
}

fn is_public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => !matches!(
            ip.octets(),
            [0 | 10 | 127 | 224..=255, ..]
                | [100, 64..=127, ..]
                | [169, 254, ..]
                | [172, 16..=31, ..]
                | [192, 0, 0 | 2, _]
                | [192, 88, 99, _]
                | [192, 168, ..]
                | [198, 18 | 19, ..]
                | [198, 51, 100, _]
                | [203, 0, 113, _]
        ),
        IpAddr::V6(ip) => {
            // Ordinary global-unicast space, less protocol assignments,
            // documentation, and the retired 6to4 transition range.
            let [first, second, ..] = ip.segments();
            (0x2000..=0x3fff).contains(&first)
                && !matches!(
                    (first, second),
                    (0x2001, 0..=0x01ff | 0x0db8) | (0x2002 | 0x3fff, _)
                )
        }
    }
}

async fn read_body(mut response: Response) -> Result<String, ToolError> {
    let status = response.status();
    if !status.is_success() {
        return Err(ToolError::ExecutionFailed(format!(
            "WebFetch HTTP status {status}"
        )));
    }
    let headers = response.headers();
    let supported = headers
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(is_supported_content_type);
    if !supported {
        return Err(ToolError::ExecutionFailed(
            "WebFetch requires UTF-8 text, JSON, or XML".into(),
        ));
    }
    if headers
        .get_all(CONTENT_ENCODING)
        .iter()
        .any(|value| !value.as_bytes().eq_ignore_ascii_case(b"identity"))
    {
        return Err(ToolError::ExecutionFailed(
            "WebFetch does not accept encoded response bodies".into(),
        ));
    }

    let declared = response.content_length();
    let mut body = Vec::with_capacity(declared.unwrap_or(0).min(MAX_BODY as u64) as usize);
    let mut truncated = false;
    while let Some(chunk) = response.chunk().await.map_err(request_error)? {
        let keep = chunk.len().min(MAX_BODY - body.len());
        body.extend_from_slice(&chunk[..keep]);
        // At the cap, stop now if bytes are known to remain (this chunk's
        // suffix, or a declared length beyond the cap) instead of waiting
        // for the next chunk.
        let more_declared = declared.is_some_and(|n| n > MAX_BODY as u64);
        if keep < chunk.len() || (body.len() == MAX_BODY && more_declared) {
            truncated = true;
            break;
        }
    }
    let mut text = match String::from_utf8(body) {
        Ok(text) => text,
        Err(err) if truncated && err.utf8_error().error_len().is_none() => {
            // The byte cap may split a UTF-8 character. Only drop that suffix.
            let valid = err.utf8_error().valid_up_to();
            let mut bytes = err.into_bytes();
            bytes.truncate(valid);
            String::from_utf8(bytes).expect("validated UTF-8 prefix")
        }
        Err(_) => {
            return Err(ToolError::ExecutionFailed(
                "WebFetch response is not UTF-8 text".into(),
            ));
        }
    };
    if truncated {
        text.push_str("\n[WebFetch response truncated at 64 KiB]");
    }
    Ok(text)
}

fn is_supported_content_type(value: &str) -> bool {
    let Ok(media_type) = value.parse::<mime::Mime>() else {
        return false;
    };
    let subtype = media_type.subtype();
    let structured = |part: mime::Name<'_>| part == mime::JSON || part == mime::XML;
    let is_structured = media_type
        .suffix()
        .map_or_else(|| structured(subtype), structured);
    !subtype.as_str().is_empty()
        && (media_type.type_() == mime::TEXT
            || (media_type.type_() == mime::APPLICATION && is_structured))
        && media_type
            .params()
            .all(|(name, value)| name != mime::CHARSET || value == mime::UTF_8)
}

fn request_error(err: reqwest::Error) -> ToolError {
    // reqwest errors may include the full URL, including credentials in
    // query strings. Only surface the error category, never the URL.
    if err.is_timeout() {
        ToolError::Timeout
    } else if err.is_redirect() {
        ToolError::ExecutionFailed("WebFetch refused a redirect".into())
    } else if err.is_connect() {
        ToolError::ExecutionFailed("WebFetch could not connect to a public address".into())
    } else {
        ToolError::ExecutionFailed("WebFetch HTTP request failed".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[test]
    fn web_fetch_refuses_nonpublic_targets() {
        for url in [
            "file:///tmp/reference.txt",
            "https://localhost/",
            "https://note.home.arpa/",
            "https://example.com:8443/",
            "https://user@example.com/",
            "http://127.0.0.1/",
            "https://[::1]/",
        ] {
            assert!(validate_target(&Url::parse(url).unwrap()).is_err(), "{url}");
        }
        assert!(validate_target(&Url::parse("https://example.com/").unwrap()).is_ok());
        for addr in [
            "127.0.0.1",
            "172.16.0.1",
            "169.254.0.10",
            "100.64.0.1",
            "192.168.1.1",
            "203.0.113.1",
            "::ffff:127.0.0.1",
            "fc00::1",
            "2001:db8::1",
        ] {
            assert!(!is_public(addr.parse().unwrap()), "{addr}");
        }
        for addr in ["93.184.216.34", "2606:4700::1"] {
            assert!(is_public(addr.parse().unwrap()), "{addr}");
        }
    }

    async fn response(media_type: &str, body: Vec<u8>) -> Response {
        serve(media_type, body.len(), body, false).await
    }

    /// Local one-shot fixture: declares `declared` bytes, sends `body`, and
    /// with `hold` keeps the connection open until the client closes it.
    async fn serve(media_type: &str, declared: usize, body: Vec<u8>, hold: bool) -> Response {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let headers = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: {media_type}\r\nContent-Length: {declared}\r\nConnection: close\r\n\r\n"
        );
        tokio::spawn(async move {
            let (mut io, _) = listener.accept().await.unwrap();
            let mut received = Vec::new();
            while !received.ends_with(b"\r\n\r\n") {
                if io.read_buf(&mut received).await.unwrap() == 0 {
                    return;
                }
            }
            if io.write_all(headers.as_bytes()).await.is_ok() {
                // The consumer may stop once it has read the bounded prefix.
                let _ = io.write_all(&body).await;
                if hold {
                    // Ends when the client drops the connection (or errors).
                    let mut sink = [0u8; 16];
                    let _ = io.read(&mut sink).await;
                }
            }
        });
        Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(3))
            .build()
            .unwrap()
            .get(format!("http://{addr}/"))
            .send()
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn web_fetch_text_cap_keeps_only_complete_characters() {
        let mut body = vec![b'a'; MAX_BODY - 1];
        body.extend_from_slice("한끝".as_bytes());
        let text = read_body(response("Text/Plain; charset=utf-8", body).await)
            .await
            .unwrap();
        let (prefix, marker) = text.split_once('\n').unwrap();
        assert_eq!(prefix.len(), MAX_BODY - 1);
        assert!(prefix.bytes().all(|b| b == b'a'));
        assert!(marker.contains("truncated"));
    }

    #[test]
    fn web_fetch_media_types_require_valid_text_forms() {
        for ok in [
            "text/plain",
            "Text/HTML",
            "application/json",
            "application/xml",
            "application/ld+json",
            "application/atom+XML",
        ] {
            assert!(is_supported_content_type(ok), "{ok}");
        }
        for bad in [
            "",
            "text",
            "text/",
            "application/+json",
            "application/json+gzip",
            "application/octet-stream",
            "image/svg+xml",
            "audio/json",
        ] {
            assert!(!is_supported_content_type(bad), "{bad}");
        }
    }

    #[tokio::test]
    async fn web_fetch_rejects_binary_and_invalid_utf8() {
        let binary = response("application/octet-stream", b"opaque file".to_vec()).await;
        assert!(matches!(
            read_body(binary).await,
            Err(ToolError::ExecutionFailed(_))
        ));
        let invalid = response("text/plain", vec![0xff]).await;
        assert!(matches!(
            read_body(invalid).await,
            Err(ToolError::ExecutionFailed(_))
        ));
    }

    #[tokio::test]
    async fn web_fetch_rejects_malformed_media_type_and_unsupported_charset() {
        for content_type in [
            "text/pl ain",
            "text/html/extra",
            "text/",
            "text/plain; charset=iso-8859-1",
            "text/plain; charset=\"utf-16\"",
            "application/json; Charset=latin1",
        ] {
            let reply = response(content_type, b"{}".to_vec()).await;
            assert!(
                matches!(read_body(reply).await, Err(ToolError::ExecutionFailed(_))),
                "{content_type}"
            );
        }
        for content_type in [
            "text/plain",
            "text/plain; format=flowed",
            "text/plain; CHARSET=UTF-8",
            "application/json; charset=\"utf-8\"",
            "text/plain; note=\"opaque; charset=latin1\"; charset=UTF-8",
        ] {
            let reply = response(content_type, b"ok".to_vec()).await;
            assert_eq!(read_body(reply).await.unwrap(), "ok", "{content_type}");
        }
    }

    #[tokio::test]
    async fn web_fetch_returns_exact_prefix_without_waiting_for_oversize_remainder() {
        // The server declares more than the cap but holds the rest until the
        // client closes; the reader must finish on the cap alone.
        let reply = serve("text/plain", MAX_BODY + 10, vec![b'a'; MAX_BODY], true).await;
        let text = read_body(reply).await.unwrap();
        let (prefix, marker) = text.split_once('\n').unwrap();
        assert_eq!(prefix.len(), MAX_BODY);
        assert!(prefix.bytes().all(|b| b == b'a'));
        assert!(marker.contains("truncated"));
    }

    #[test]
    fn web_fetch_redirect_policy_limits_hops_and_downgrades() {
        let hop = |n: usize| Url::parse(&format!("https://example.com/{n}")).unwrap();
        let chain = |len: usize| (0..len).map(hop).collect::<Vec<_>>();
        let next = Url::parse("https://example.org/next").unwrap();
        // `previous` includes the original request: five followed redirects
        // are the last allowed, the sixth is refused.
        assert!(validate_redirect(&next, &chain(5)).is_ok());
        assert!(validate_redirect(&next, &chain(6)).is_err());
        let plain = Url::parse("http://example.org/next").unwrap();
        assert!(validate_redirect(&plain, &chain(1)).is_err());
        let http_origin = [plain.clone()];
        assert!(validate_redirect(&next, &http_origin).is_ok());
        assert!(validate_redirect(&plain, &http_origin).is_ok());
        let private = Url::parse("https://localhost/next").unwrap();
        assert!(validate_redirect(&private, &chain(1)).is_err());
    }
}
