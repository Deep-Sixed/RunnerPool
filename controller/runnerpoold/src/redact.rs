//! Removes credentials from text before it leaves the process through `runnerpoold mcp`.
//!
//! Nothing that is reported should hold one in the first place: this is the second line of
//! defence, for text RunnerPool did not write (runner output, error messages). It errs
//! towards removing too much.

pub const MARK: &str = "[redacted]";

/// Prefixes of credentials that can be on this host: GitHub tokens, Google OAuth tokens and
/// client secrets, and `eyJ`, the start of any base64 JSON (JIT configs and JWTs).
const PREFIXES: [&str; 11] =
    ["ghp_", "gho_", "ghu_", "ghs_", "ghr_", "github_pat_", "ya29.", "1//", "GOCSPX-", "eyJ", "AIza"];

/// A name ending in one of these, then `=` or `:`, has its value removed.
const SECRET_NAMES: [&str; 9] =
    ["token", "secret", "password", "passwd", "jitconfig", "jit_config", "api_key", "apikey", "private_key"];

/// Shortest run that is treated as an opaque credential in runner output. A GitHub runner
/// registration token and an RSA key line are longer than this, a UUID is lower-case.
const OPAQUE: usize = 40;

pub struct Redactor {
    known: Vec<String>,
}

fn token_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | '/' | '+' | '=' | '~' | '%')
}

fn opaque(run: &str) -> bool {
    // Judged by path segment for paths, so long file names in runner output survive.
    let long = |s: &str| {
        s.len() >= OPAQUE
            && s.bytes().any(|b| b.is_ascii_uppercase())
            && s.bytes().any(|b| b.is_ascii_lowercase())
            && s.bytes().any(|b| b.is_ascii_digit())
    };
    if run.starts_with('/') || run.starts_with("./") { run.split('/').any(long) } else { long(run) }
}

impl Redactor {
    /// `known` are the exact secrets this process holds.
    pub fn new(known: impl IntoIterator<Item = String>) -> Redactor {
        let mut known: Vec<String> =
            known.into_iter().map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect();
        known.sort_by_key(|s| std::cmp::Reverse(s.len()));
        Redactor { known }
    }

    /// Known secrets, recognizable credentials, and values that are named as secrets.
    pub fn text(&self, s: &str) -> String {
        self.scan(s, false)
    }

    /// Runner output: also any long opaque string, and private key blocks across lines.
    pub fn log(&self, lines: &[String]) -> Vec<String> {
        let mut in_key = false;
        lines
            .iter()
            .map(|l| {
                let begins = l.contains("-----BEGIN") && l.contains("PRIVATE KEY");
                let hide = in_key || begins;
                in_key = hide && !l.contains("-----END");
                if hide { MARK.to_string() } else { self.scan(l, true) }
            })
            .collect()
    }

    fn scan(&self, s: &str, opaque_too: bool) -> String {
        let mut s = s.to_string();
        for k in &self.known {
            s = s.replace(k.as_str(), MARK);
        }
        let mut out = String::with_capacity(s.len());
        // Set after `name=`, `name:` or `Bearer`: the next run is the value.
        let mut value_next = false;
        let mut rest = s.as_str();
        while let Some(c) = rest.chars().next() {
            if !token_char(c) {
                out.push(c);
                // `token: "x"` and `"token": "x"` still lead to the value; anything else ends it.
                if value_next && !matches!(c, ' ' | '"' | '\'' | ':' | '\\') {
                    value_next = false;
                }
                if c == ':' && ends_with_secret_name(&out[..out.len() - 1]) {
                    value_next = true;
                }
                rest = &rest[c.len_utf8()..];
                continue;
            }
            let end = rest.find(|c| !token_char(c)).unwrap_or(rest.len());
            let (run, tail) = rest.split_at(end);
            rest = tail;
            if value_next {
                // `Authorization: Bearer x`, `token: Bearer x`: the scheme is not the value.
                if is_scheme(run) {
                    out.push_str(run);
                } else {
                    out.push_str(MARK);
                    value_next = false;
                }
                continue;
            }
            // `name=value` inside one run (an environment assignment or a URL query).
            if let Some((name, value)) = run.split_once('=') {
                if ends_with_secret_name(name) {
                    out.push_str(name);
                    out.push('=');
                    if value.is_empty() {
                        value_next = true
                    } else {
                        out.push_str(MARK)
                    }
                    continue;
                }
            }
            if let Some(at) = PREFIXES.iter().filter_map(|p| find_prefix(run, p)).min() {
                out.push_str(&run[..at]);
                out.push_str(MARK);
            } else if opaque_too && opaque(run) {
                out.push_str(MARK);
            } else {
                out.push_str(run);
                value_next = is_scheme(run);
            }
        }
        out
    }
}

fn is_scheme(run: &str) -> bool {
    run.eq_ignore_ascii_case("bearer")
}

/// Where a credential with `prefix` starts in `run`: at a boundary, with enough after it.
fn find_prefix(run: &str, prefix: &str) -> Option<usize> {
    run.match_indices(prefix).map(|(i, _)| i).find(|&i| {
        let boundary = !run[..i].ends_with(|c: char| c.is_ascii_alphanumeric());
        boundary && run.len() - i >= prefix.len() + 8
    })
}

fn ends_with_secret_name(s: &str) -> bool {
    let s = s.trim_end_matches(['"', '\'', '\\', ' ']);
    let tail: String = s.chars().rev().take(16).collect::<Vec<_>>().into_iter().rev().collect();
    let tail = tail.to_ascii_lowercase().replace('-', "_");
    SECRET_NAMES.iter().any(|n| tail.ends_with(n)) || tail.ends_with("authorization")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn r() -> Redactor {
        Redactor::new(["s3cr3t-value\n".to_string()])
    }

    #[test]
    fn removes_credentials_in_every_form() {
        // Built at run time so secret scanners do not flag this file.
        let gh = format!("ghp{}{}", "_", "a1B2".repeat(9));
        let jit = format!("ey{}{}", "J", "hZ2VudCI6".repeat(8));
        let ya = format!("ya29{}{}", ".", "a0AfB_by".repeat(4));
        for (text, secret) in [
            ("x s3cr3t-value y".to_string(), "s3cr3t-value"),
            (format!("cloning https://x:{gh}@github.com/o/r"), gh.as_str()),
            (format!("ACTIONS_RUNNER_INPUT_JITCONFIG={jit}"), jit.as_str()),
            (format!("--jitconfig {jit}"), jit.as_str()),
            (format!("got {ya}."), ya.as_str()),
            ("Authorization: Bearer abc.def".into(), "abc.def"),
            ("authorization: opaque1".into(), "opaque1"),
            ("curl -H 'Bearer abcdef'".into(), "abcdef"),
            ("wss://h/x?session_id=1&colab-runtime-proxy-token=pq%3D7&z=1".into(), "pq%3D7"),
            (r#"{"token": "tiny", "n": 1}"#.into(), "tiny"),
            (r#"{\"client_secret\":\"tiny\"}"#.into(), "tiny"),
            ("PASSWORD= hunter2".into(), "hunter2"),
        ] {
            let out = r().text(&text);
            assert!(!out.contains(secret), "{text:?} -> {out:?}");
            assert!(out.contains(MARK), "{text:?} -> {out:?}");
        }
    }

    #[test]
    fn logs_also_lose_opaque_strings_and_private_keys() {
        let opaque = "Ab3".repeat(20);
        let lines = [
            format!("value {opaque}"),
            "-----BEGIN RSA PRIVATE KEY-----".into(),
            "short".into(),
            "-----END RSA PRIVATE KEY-----".into(),
            "after".into(),
        ];
        assert_eq!(r().log(&lines), ["value [redacted]", MARK, MARK, MARK, "after"]);
    }

    #[test]
    fn ordinary_text_is_kept() {
        for text in [
            "2026-12-25T10:00:00+0000 p70 podman[12]: Running job: test-local (3.12)",
            "rp-w-p70a-ct-ab12cd34.service: Main process exited, code=exited, status=1/FAILURE",
            "/runner/_work/OmniLink/OmniLink/tests/integration/test_Browser3_sessions.py",
            "sha256:9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08",
            "https://github.com/Deep-Sixed/RunnerPool-Qualification/actions/runs/51767659114",
            "tokens used: 12",
            "caf\u{e9} \u{2714} done",
        ] {
            assert_eq!(r().text(text), text);
            assert_eq!(r().log(&[text.to_string()]), [text]);
        }
    }
}
