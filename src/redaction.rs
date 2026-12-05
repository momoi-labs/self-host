//! Remove secret values before output leaves the Host: a native launch's
//! Variable values on their way to s6-log, and the credentials of a Git build
//! on their way to its Task stages. Prefix buffering covers a value split
//! across reads without delaying other output.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::LazyLock;

#[derive(Clone)]
pub(crate) struct Redactor {
    values: Vec<Vec<u8>>,
    pending: Vec<u8>,
}

impl Redactor {
    pub(crate) fn new(environment: &[(String, String)]) -> Self {
        Self::from_values(
            environment
                .iter()
                .map(|(_, value)| value.as_bytes().to_vec()),
        )
    }

    fn from_values(values: impl IntoIterator<Item = Vec<u8>>) -> Self {
        let mut values: Vec<Vec<u8>> = values
            .into_iter()
            .filter(|value| !value.is_empty())
            .collect();
        values.sort_by_key(|value| std::cmp::Reverse(value.len()));
        values.dedup();
        Self {
            values,
            pending: Vec::new(),
        }
    }

    pub(crate) fn push(&mut self, bytes: &[u8], end: bool) -> Vec<u8> {
        self.pending.extend_from_slice(bytes);
        let mut output = Vec::new();
        let mut at = 0;
        while at < self.pending.len() {
            let remaining = &self.pending[at..];
            if !end
                && self
                    .values
                    .iter()
                    .any(|value| value.len() > remaining.len() && value.starts_with(remaining))
            {
                break;
            }
            if let Some(value) = self
                .values
                .iter()
                .find(|value| remaining.starts_with(value))
            {
                output.extend_from_slice(b"[redacted]");
                at += value.len();
            } else {
                output.push(self.pending[at]);
                at += 1;
            }
        }
        self.pending.drain(..at);
        output
    }

    /// Merge pipe readers before matching, and flush only when all have closed.
    pub(crate) fn forward(
        mut self,
        chunks: std::sync::mpsc::Receiver<Vec<u8>>,
        mut output: impl std::io::Write,
    ) -> std::io::Result<()> {
        for bytes in chunks {
            output.write_all(&self.push(&bytes, false))?;
        }
        output.write_all(&self.push(&[], true))
    }
}

const SECRET_FLOOR: usize = 4;
const ARGUMENT_FLOOR: usize = 8;
pub(crate) const LINE_CHARS: usize = 1024;

const SECRET_NAMES: [&str; 8] = [
    "TOKEN",
    "SECRET",
    "PASSWORD",
    "PASS",
    "KEY",
    "AUTH",
    "CREDENTIAL",
    "PRIVATE",
];
#[derive(Clone, Default)]
pub struct Secrets(Vec<Vec<u8>>);

impl std::fmt::Debug for Secrets {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Secrets({})", self.0.len())
    }
}

impl Secrets {
    fn add(&mut self, value: &str) {
        if value.is_empty() {
            return;
        }
        self.0.push(value.as_bytes().to_vec());
        let encoded = url_encode(value);
        if encoded != value {
            self.0.push(encoded.into_bytes());
        }
    }
    pub fn add_credential(&mut self, username: &str, value: &str) {
        self.add(value);
        if !value.is_empty() {
            self.add(&base64(format!("{username}:{value}").as_bytes()));
            self.add(&format!("{username}:{value}"));
        }
    }
    pub fn add_url_userinfo(&mut self, url: &str) {
        let authority = url
            .split_once("://")
            .map_or(url, |(_, rest)| rest)
            .split('/')
            .next()
            .unwrap_or_default();
        let Some((userinfo, _)) = authority.rsplit_once('@') else {
            return;
        };
        match userinfo.split_once(':') {
            Some((username, password)) => self.add_credential(username, password),
            None if userinfo.len() >= ARGUMENT_FLOOR => self.add(userinfo),
            None => {}
        }
    }
    pub fn add_secret(&mut self, value: &str) {
        if value.len() < SECRET_FLOOR {
            return;
        }
        self.add(value);
        self.add(&base64(value.as_bytes()));
        if value.contains('\n') {
            for line in value.lines().map(str::trim) {
                if line.len() >= ARGUMENT_FLOOR {
                    self.add(line);
                }
            }
        }
    }

    pub fn add_path(&mut self, path: &Path) {
        self.add(&path.to_string_lossy());
    }
    pub fn with_build_args(&self, args: &BTreeMap<String, String>) -> Self {
        let mut secrets = self.clone();
        for (name, value) in args {
            let upper = name.to_ascii_uppercase();
            if !upper.starts_with("SELF_HOST_GIT_")
                && value.len() >= ARGUMENT_FLOOR
                && SECRET_NAMES.iter().any(|word| upper.contains(word))
            {
                secrets.add(value);
                secrets.add(&base64(value.as_bytes()));
            }
        }
        secrets
    }

    pub(crate) fn lines(&self) -> LogLines {
        LogLines {
            escape: Escape::Text,
            redactor: Redactor::from_values(self.0.iter().cloned()),
            line: Vec::new(),
            truncated: false,
        }
    }
}

fn base64(value: &[u8]) -> String {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD.encode(value)
}

fn url_encode(value: &str) -> String {
    let mut encoded = String::new();
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            encoded.push(byte as char);
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    encoded
}

#[derive(Clone, Copy)]
enum Escape {
    Text,
    Start,
    Control,
    Command,
    CommandEnd,
}
pub(crate) struct LogLines {
    escape: Escape,
    redactor: Redactor,
    line: Vec<u8>,
    truncated: bool,
}

impl LogLines {
    pub(crate) fn push(&mut self, bytes: &[u8], end: bool) -> Vec<String> {
        let mut plain = Vec::with_capacity(bytes.len());
        for &byte in bytes {
            self.escape = match (self.escape, byte) {
                (Escape::Text, 0x1b) => Escape::Start,
                (Escape::Text, b'\r') => Escape::Text,
                (Escape::Text, byte) => {
                    plain.push(byte);
                    Escape::Text
                }
                (Escape::Start, b'[') => Escape::Control,
                (Escape::Start, b']') => Escape::Command,
                (Escape::Start, _) => Escape::Text,
                (Escape::Control, 0x40..=0x7e) => Escape::Text,
                (Escape::Control, _) => Escape::Control,
                (Escape::Command, 0x07) => Escape::Text,
                (Escape::Command, 0x1b) => Escape::CommandEnd,
                (Escape::Command, _) => Escape::Command,
                (Escape::CommandEnd, _) => Escape::Text,
            };
        }
        let redacted = self.redactor.push(&plain, end);
        let mut lines = Vec::new();
        for byte in redacted {
            if byte == b'\n' {
                lines.push(self.finish_line());
            } else if self.line.len() < LINE_CHARS * 4 {
                self.line.push(byte);
            } else {
                self.truncated = true;
            }
        }
        if end && !self.line.is_empty() {
            lines.push(self.finish_line());
        }
        lines
    }

    fn finish_line(&mut self) -> String {
        let line = String::from_utf8_lossy(&std::mem::take(&mut self.line)).into_owned();
        let truncated = std::mem::take(&mut self.truncated);
        let mut line = redact_patterns(&line, truncated);
        if line.chars().count() > LINE_CHARS {
            line = redact_patterns(&line.chars().take(LINE_CHARS).collect::<String>(), true);
        }
        line
    }
}

static URL_USERINFO: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"(?i)(https?://)[^/\s:@]+:[^/\s@]+@").unwrap());
static CUT_USERINFO: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"(?i)(https?://)[^/\s:@]+:[^/\s@]*$").unwrap());
static AUTHORIZATION: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"(?i)(authorization:\s*(?:bearer|basic)\s+)\S+").unwrap());

fn redact_patterns(line: &str, truncated: bool) -> String {
    let line = URL_USERINFO.replace_all(line, "${1}[redacted]@");
    let line = AUTHORIZATION.replace_all(&line, "${1}[redacted]");
    if truncated {
        CUT_USERINFO
            .replace_all(&line, "${1}[redacted]")
            .into_owned()
    } else {
        line.into_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn masks_split_values_and_longer_values_without_buffering_unrelated_lines() {
        let mut redactor = Redactor::new(&[
            ("A".into(), "token".into()),
            ("B".into(), "token-long".into()),
            ("EMPTY".into(), "".into()),
        ]);
        assert_eq!(redactor.push(b"started\n", false), b"started\n");
        assert_eq!(redactor.push(b"value: to", false), b"value: ");
        assert!(redactor.push(b"ken-lo", false).is_empty());
        assert_eq!(redactor.push(b"ng\n", false), b"[redacted]\n");
        assert_eq!(redactor.push(b"token", true), b"[redacted]");
        assert_eq!(redactor.push(b"to", true), b"to");
    }
    #[test]
    fn matches_short_and_overlapping_values_and_flushes_the_last_prefix() {
        let mut redactor = Redactor::new(&[
            ("A".into(), "aba".into()),
            ("B".into(), "bab".into()),
            ("C".into(), "1".into()),
        ]);
        assert_eq!(redactor.push(b"xabab1", false), b"x[redacted]b[redacted]");
        assert!(redactor.push(b"ab", false).is_empty());
        assert_eq!(redactor.pending.len(), 2);
        assert_eq!(redactor.push(b"", true), b"ab");
        assert!(redactor.pending.is_empty());
        let ordinary = vec![b'z'; 20_000];
        assert_eq!(redactor.push(&ordinary, false), ordinary);
        assert!(redactor.pending.is_empty());
    }

    #[test]
    fn combined_output_keeps_a_prefix_when_one_pipe_closes_and_flushes_at_final_eof() {
        let (stdout, chunks) = std::sync::mpsc::sync_channel(4);
        let stderr = stdout.clone();
        stdout.send(b"value: token-".to_vec()).unwrap();
        drop(stdout);
        stderr.send(b"long\nlast: token-".to_vec()).unwrap();
        drop(stderr);

        let mut log = Vec::new();
        Redactor::new(&[("TOKEN".into(), "token-long".into())])
            .forward(chunks, &mut log)
            .unwrap();
        assert_eq!(log, b"value: [redacted]\nlast: token-");
    }

    fn redact(secrets: &Secrets, chunks: &[&[u8]]) -> Vec<String> {
        let mut lines = secrets.lines();
        let mut output = Vec::new();
        for chunk in chunks {
            output.extend(lines.push(chunk, false));
        }
        output.extend(lines.push(&[], true));
        output
    }

    #[test]
    fn build_logs_cut_secrets_split_by_reads_and_terminal_codes() {
        let mut secrets = Secrets::default();
        secrets.add_secret("hunter2-token");
        assert_eq!(
            redact(&secrets, &[b"a hunter2-", b"token b\n"]),
            ["a [redacted] b"]
        );
        assert_eq!(
            redact(&secrets, &[b"\x1b[31mhunt", b"er2\x1b[0m-to\rken\r\n"]),
            ["[redacted]"]
        );
    }

    #[test]
    fn build_logs_cut_encoded_and_multiline_secrets() {
        let mut secrets = Secrets::default();
        secrets.add_secret("p@ss word/1");
        let key = "-----BEGIN KEY-----\nMIIEpAIBAAKCAQEA1\nabc\n-----END KEY-----";
        secrets.add_secret(key);
        let base64 = super::base64(b"p@ss word/1");
        assert_eq!(
            redact(
                &secrets,
                &[format!("p%40ss%20word%2F1 {base64}\nline MIIEpAIBAAKCAQEA1 abc\n").as_bytes()]
            ),
            ["[redacted] [redacted]", "line [redacted] abc"]
        );
        let mut short = Secrets::default();
        short.add_secret("abc");
        assert_eq!(redact(&short, &[b"abc\n"]), ["abc"]);
    }

    #[test]
    fn build_logs_cut_credentials_urls_headers_and_host_paths() {
        let mut secrets = Secrets::default();
        secrets.add_credential("robot", "registry-pass");
        secrets.add_url_userinfo("https://git:repo-token@example.com/app.git");
        secrets.add_url_userinfo("https://ghp-only-token@example.com/app.git");
        secrets.add_url_userinfo("ssh://git@example.com/app.git");
        secrets.add_path(Path::new("/var/lib/self-host/source/work-1"));
        let auth = super::base64(b"robot:registry-pass");
        let output = redact(
            &secrets,
            &[
                format!("auth {auth}\n").as_bytes(),
                b"clone https://git:repo-token@example.com/app.git\n",
                b"fetch https://someone:other@example.com/x\n",
                b"token ghp-only-token, COPY .git .git\n",
                b"Authorization: Bearer abc.def\n",
                b"authorization: basic Zm9vOmJhcg==\n",
                b"load /var/lib/self-host/source/work-1/checkout/Dockerfile\n",
            ],
        );
        assert_eq!(
            output,
            [
                "auth [redacted]",
                "clone https://[redacted]@example.com/app.git",
                "fetch https://[redacted]@example.com/x",
                "token [redacted], COPY .git .git",
                "Authorization: Bearer [redacted]",
                "authorization: basic [redacted]",
                "load [redacted]/checkout/Dockerfile",
            ]
        );
        assert!(output.iter().all(|line| !line.contains("repo-token")));
    }

    #[test]
    fn only_secret_named_build_args_are_cut() {
        let args = BTreeMap::from([
            ("DEBUG".to_string(), "1".to_string()),
            ("ROOT".to_string(), "/".to_string()),
            ("BASE_PATH".to_string(), "/interview-kit".to_string()),
            ("NPM_TOKEN".to_string(), "npm-secret-value".to_string()),
            ("API_KEY".to_string(), "short".to_string()),
            (
                "SELF_HOST_GIT_COMMIT".to_string(),
                "0123456789abcdef".to_string(),
            ),
        ]);
        let secrets = Secrets::default().with_build_args(&args);
        assert_eq!(
            redact(
                &secrets,
                &[b"1 / /interview-kit npm-secret-value short 0123456789abcdef\n"]
            ),
            ["1 / /interview-kit [redacted] short 0123456789abcdef"]
        );
    }

    #[test]
    fn long_lines_are_cut_without_leaking_a_cut_url_password() {
        let secrets = Secrets::default();
        let mut line = "x".repeat(1000).into_bytes();
        line.extend_from_slice(b" https://user:password-that-is-cut");
        line.extend(std::iter::repeat_n(b'y', 1 << 20));
        line.push(b'\n');
        let output = redact(&secrets, &[&line]);
        assert_eq!(output.len(), 1);
        assert!(output[0].chars().count() <= LINE_CHARS);
        assert!(!output[0].contains("pass"));
    }
}
