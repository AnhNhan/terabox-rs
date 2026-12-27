//! The share link a launch carries, if the command line carries one — what the desktop entry's
//! `%U` hands the window, and what a second activation hands the window that already exists. Pure
//! over argv, and kept away from the window so the rules are testable; the deep-link shapes and
//! why this walk is widened the way it is belong to `terabox-ui-module`.

use std::ffi::OsStr;

use terabox_core::share::ShareRef;

/// What the argument list said about itself.
#[derive(Debug, Clone, PartialEq)]
pub enum Argument {
    /// A link to open: an https share link in any of its forms, a bare code, or a `terabox://`
    /// token carrying one. The string is what the Share view puts in its input box, so it keeps
    /// the shape the person clicked rather than a rebuilt canonical URL.
    Share(String),
    /// A web-to-desktop transfer ticket (`terabox://transfer/?browserid=…&seq=…`) emitted by the
    /// TeraBox web page's Download button. Redeemed against `/api/invoker/{register,ack}` rather
    /// than opened as a share link.
    Invoker { browser_id: String, seq: String },
    /// Something that looks like it meant to be a link but holds no share code. Reported, not
    /// swallowed: a hand-off that silently did nothing reads as a broken launcher.
    Unrecognized(String),
}

/// The first argument, after the program name, that is or carries a link.
///
/// Tokens that are plainly not links — flags, local paths the entry passed as `%f`, anything
/// without a URL or scheme in it — are skipped in silence; only a token that reaches for a link
/// and misses gets [`Argument::Unrecognized`].
pub fn from_args<I, S>(args: I) -> Option<Argument>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let mut missed = None;
    for arg in args {
        // Non-UTF-8 arguments cannot name a share link; leave them for core to ignore.
        let Some(token) = arg.as_ref().to_str() else {
            continue;
        };
        let trimmed = token.trim();
        if trimmed.is_empty() {
            continue;
        }

        if let Some(rest) = scheme_token(trimmed) {
            match unwrapped(rest) {
                Some(arg) => return Some(arg),
                None => missed.get_or_insert_with(|| Argument::Unrecognized(trimmed.to_string())),
            };
            continue;
        }

        if looks_like_link(trimmed) {
            match classified(trimmed) {
                Some(link) => return Some(Argument::Share(link)),
                None => missed.get_or_insert_with(|| Argument::Unrecognized(trimmed.to_string())),
            };
            continue;
        }

        // A bare share code is a legitimate argument and looks like nothing else: no scheme, no
        // dot, no slash. But core is deliberately generous — `code_of` takes any word without a
        // slash or dot as a code — so claiming every plain word would turn a mistyped flag value
        // into a share that fails on the network. The shape gate is the honest part of the CLI's
        // leniency: long enough to be a code, code alphabet, not a flag.
        if looks_like_bare_code(trimmed) && ShareRef::parse(trimmed).is_ok() {
            return Some(Argument::Share(trimmed.to_string()));
        }
    }
    missed
}

/// The token is a deep link in the `terabox:` scheme; the payload is what follows `terabox:`.
fn scheme_token(token: &str) -> Option<&str> {
    let (head, rest) = token.split_once(":")?;
    if head.eq_ignore_ascii_case("terabox") && !rest.is_empty() {
        Some(rest)
    } else {
        None
    }
}

/// A `terabox://` payload unwrapped to a share link or a web-invoker transfer ticket.
///
/// Two shapes arrive:
/// - `terabox://transfer/?browserid=…&seq=…` (the web page's Download button): carries an
///   invoker ticket (`browserid` + `seq`), never a share code.
/// - `terabox://h5?url=https%3A%2F%2F…` (or `terabox://share/s/1AbCdEf`): wraps a real https
///   share link in a query value or `/s/<code>` path segment.
///
/// Query values are only accepted as wrapped share links when the decoded value itself looks
/// like a link (`looks_like_link`) or carries `/s/` or `surl=`, so arbitrary query values
/// (`browserid=…`, base64 tokens) are never misread as bare share codes by `ShareRef::parse`.
fn unwrapped(payload: &str) -> Option<Argument> {
    let target = payload.strip_prefix("//").unwrap_or(payload);
    let (route, query) = target.split_once('?').unwrap_or((target, ""));
    let route_name = route.trim_matches('/');

    if route_name.eq_ignore_ascii_case("transfer")
        && let Some((browser_id, seq)) = invoker_params(query)
    {
        return Some(Argument::Invoker { browser_id, seq });
    }

    // The wrapped link first: it survives percent encoding because the code inside it has to be
    // found before it can be read.
    if let Some(link) = query
        .split('&')
        .filter_map(|pair| pair.split_once('=').map(|(_, value)| value))
        .find_map(wrapped_query_link)
    {
        return Some(Argument::Share(link));
    }
    // Then a code sitting in the payload's own path, if it has one.
    share_code_in(target).map(Argument::Share)
}

/// Extract `(browserid, seq)` from a `terabox://transfer/?…` query string, percent-decoding
/// any escaped bytes (e.g. `%3D` → `=`).
fn invoker_params(query: &str) -> Option<(String, String)> {
    let mut browser_id = None;
    let mut seq = None;
    for pair in query.split('&') {
        let Some((k, v)) = pair.split_once('=') else {
            continue;
        };
        let decoded = percent_decode(v);
        let trimmed = decoded.trim();
        if trimmed.is_empty() {
            continue;
        }
        if k.eq_ignore_ascii_case("browserid") {
            browser_id = Some(trimmed.to_string());
        } else if k.eq_ignore_ascii_case("seq") {
            seq = Some(trimmed.to_string());
        }
    }
    Some((browser_id?, seq?))
}

/// A query parameter value inside a `terabox://` URL that wraps an actual share URL.
/// Rejects bare tokens without a host/scheme or `/s/`/`surl=` marker so opaque parameter values
/// (like `browserid=…`) are never accepted by `ShareRef::parse`'s bare-code fallback.
fn wrapped_query_link(raw_value: &str) -> Option<String> {
    let decoded = percent_decode(raw_value);
    for candidate in [raw_value, decoded.as_str()] {
        if (looks_like_link(candidate) || candidate.contains("/s/") || candidate.contains("surl="))
            && ShareRef::parse(candidate).is_ok()
        {
            return Some(candidate.to_string());
        }
    }
    None
}

/// A link-shaped token that is not in the `terabox:` scheme: an https share link, a mirror's
/// `?surl=` form, or something else carrying a terabox host.
fn classified(token: &str) -> Option<String> {
    if ShareRef::parse(token).is_ok() {
        return Some(token.to_string());
    }
    let decoded = percent_decode(token);
    if decoded != token && ShareRef::parse(&decoded).is_ok() {
        return Some(decoded);
    }
    None
}

/// Whether the token reached for a link, so missing one is worth reporting.
fn looks_like_link(token: &str) -> bool {
    token.contains("://") || token.contains(".terabox.") || token.contains("terabox.com")
}

/// Whether a token with no scheme and no host could be a share code: codes are the base64url-ish
/// strings the site puts after `/s/`, at least a dozen characters, never starting with a dash.
fn looks_like_bare_code(token: &str) -> bool {
    token.len() >= 12
        && !token.starts_with('-')
        && token
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// The share code inside a payload, as a `/s/<code>` segment found anywhere in it. Bare codes are
/// not looked for here, because a deep-link payload's own path is a route name rather than a code.
fn share_code_in(path: &str) -> Option<String> {
    let (_, code) = path.split_once("/s/")?;
    let segment = code.split(['/', '?']).next().unwrap_or(code);
    (!segment.is_empty()).then(|| segment.to_string())
}

/// Percent-decode ASCII `%XX` escapes in a query parameter value (`%3A`, `%2F`, `%3D`, etc.).
fn percent_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_nibble(bytes[i + 1]), hex_nibble(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).unwrap_or_else(|_| value.to_string())
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn first(args: &[&str]) -> Option<Argument> {
        from_args(args.iter())
    }

    #[test]
    fn an_ordinary_launch_carries_nothing() {
        assert_eq!(first(&[]), None);
        assert_eq!(first(&["terabox-ui"]), None);
        // A flag and a local path are not links, and not reported as failed ones either.
        assert_eq!(first(&["--verbose", "/home/me/photo.png"]), None);
        // Nor is a plain word that happens to be a core-parseable "code": core takes any
        // slash-free word, the launcher must not.
        assert_eq!(first(&["terabox", "docs", "--account", "me"]), None);
    }

    #[test]
    fn the_https_forms_core_reads_are_links() {
        for link in [
            "https://1024terabox.com/s/1TestPathCode0123456789",
            "https://www.terabox.app/sharing/link?surl=TestSurlABCDEFGHIJKLMN",
            "https://www.terabox.com/s/1AbCdEf?pwd=old1",
        ] {
            assert_eq!(first(&[link]), Some(Argument::Share(link.to_string())));
        }
    }

    #[test]
    fn a_bare_code_is_a_link() {
        assert_eq!(
            first(&["1TestPathCode0123456789"]),
            Some(Argument::Share("1TestPathCode0123456789".to_string()))
        );
    }

    #[test]
    fn the_scheme_form_carries_the_link_it_wraps() {
        // A wrapped deep link: the real link, escaped, in a query parameter.
        let arg = "terabox://h5?url=https%3A%2F%2Fwww.terabox.com%2Fs%2F1AbCdEf";
        assert_eq!(
            first(&[arg]),
            Some(Argument::Share(
                "https://www.terabox.com/s/1AbCdEf".to_string()
            ))
        );
    }

    #[test]
    fn a_scheme_token_holding_a_path_share_still_counts() {
        assert_eq!(
            first(&["terabox://share/s/1AbCdEf"]),
            Some(Argument::Share("1AbCdEf".to_string()))
        );
    }

    #[test]
    fn a_scheme_token_that_is_only_a_route_is_reported_not_swallowed() {
        // terabox://h5?url=… with no share link inside: an app route, and nothing this window can
        // open. Saying so beats launching a window that did nothing.
        assert_eq!(
            first(&["terabox://vipScanAnim"]),
            Some(Argument::Unrecognized("terabox://vipScanAnim".to_string()))
        );
        // A route carrying base64 or key=value query params without a share URL must not mistake
        // a query value for a bare share code.
        assert_eq!(
            first(&["terabox://vipScanAnim?dWs9MTIzNDU=&dmlwTGV2ZWw9Mg=="]),
            Some(Argument::Unrecognized(
                "terabox://vipScanAnim?dWs9MTIzNDU=&dmlwTGV2ZWw9Mg==".to_string()
            ))
        );
    }

    #[test]
    fn a_transfer_scheme_token_carries_the_invoker_ticket() {
        let arg = "terabox://transfer/?browserid=cOcZFaNlbSnNWjqRLIgZHnVsTzjtHLwwC5qq4Y7MdgHLhn4NL4WZiXQ4-kg%3D&seq=123456";
        assert_eq!(
            first(&[arg]),
            Some(Argument::Invoker {
                browser_id: "cOcZFaNlbSnNWjqRLIgZHnVsTzjtHLwwC5qq4Y7MdgHLhn4NL4WZiXQ4-kg="
                    .to_string(),
                seq: "123456".to_string(),
            })
        );
    }

    #[test]
    fn the_link_is_the_first_argument_that_is_one() {
        assert_eq!(
            first(&["--account", "me", "https://1024terabox.com/s/1AbCdEf"]),
            Some(Argument::Share(
                "https://1024terabox.com/s/1AbCdEf".to_string()
            ))
        );
    }
}
