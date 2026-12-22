//! HTTP to a running Qulight server: the query API, `/health`, and one OTLP request for
//! `init --check`. Endpoint and key come from the hook settings (`QULIGHT_ENDPOINT`,
//! `QULIGHT_API_KEY`, `hook.toml`).

use std::fmt::Write as _;
use std::io::{Read, Write};
use std::time::Duration;

use qulight_hook::Config;
use qulight_hook::transport::{http_agent, without_userinfo};

use crate::Failure;

/// Time allowed for one query (a month-wide list or a text search can take seconds).
const QUERY_TIMEOUT: Duration = Duration::from_mins(2);

/// Time allowed to connect.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);

/// An answer, read up to a size limit.
#[derive(Debug)]
pub(crate) struct Resp {
    pub(crate) status: u16,
    pub(crate) body: Vec<u8>,
    /// The body was longer than the limit and was cut.
    pub(crate) truncated: bool,
}

impl Resp {
    pub(crate) fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }

    pub(crate) fn json(&self) -> Result<serde_json::Value, Failure> {
        serde_json::from_slice(&self.body)
            .map_err(|e| Failure::failed(format!("the server answered with bad JSON: {e}")))
    }
}

/// A client for one server.
pub(crate) struct Client {
    base: String,
    key: Option<String>,
    insecure: Option<String>,
    agent: ureq::Agent,
}

impl Client {
    pub(crate) fn new(config: &Config) -> Self {
        // `signal_url` strips a signal path given with the endpoint, like the hook does.
        let traces = config.signal_url("traces");
        let base = traces
            .strip_suffix("/v1/traces")
            .unwrap_or(&traces)
            .to_owned();
        Self {
            base,
            key: config.api_key.clone(),
            insecure: config.insecure_endpoint(),
            agent: http_agent(&format!("qulight/{}", crate::VERSION)),
        }
    }

    /// The server URL without any user name or password in it.
    pub(crate) fn shown(&self) -> String {
        without_userinfo(&self.base)
    }

    pub(crate) fn has_key(&self) -> bool {
        self.key.is_some()
    }

    /// A copy that sends no key (to learn whether the server takes data without one).
    pub(crate) fn without_key(&self) -> Self {
        Self {
            base: self.base.clone(),
            key: None,
            insecure: self.insecure.clone(),
            agent: self.agent.clone(),
        }
    }

    /// A copy that sends `key`.
    pub(crate) fn with_key(&self, key: String) -> Self {
        Self {
            base: self.base.clone(),
            key: Some(key),
            insecure: self.insecure.clone(),
            agent: self.agent.clone(),
        }
    }

    fn unreachable(&self, e: &ureq::Error) -> Failure {
        Failure::failed(format!(
            "cannot reach Qulight Observability at {} ({e}). Start the server with `qulight serve`, or set QULIGHT_ENDPOINT to where it runs.",
            self.shown()
        ))
    }

    fn checked(&self) -> Result<(), Failure> {
        match &self.insecure {
            Some(why) => Err(Failure::failed(why.clone())),
            None => Ok(()),
        }
    }

    fn get_response(
        &self,
        path_and_query: &str,
        timeout: Duration,
    ) -> Result<ureq::http::Response<ureq::Body>, Failure> {
        self.checked()?;
        let url = format!("{}{path_and_query}", self.base);
        let mut request = self.agent.get(&url);
        if let Some(key) = &self.key {
            request = request.header("Authorization", &format!("Bearer {key}"));
        }
        request
            .config()
            .timeout_global(Some(timeout))
            .timeout_connect(Some(CONNECT_TIMEOUT.min(timeout)))
            .build()
            .call()
            .map_err(|e| self.unreachable(&e))
    }

    /// GETs a stream (Server-Sent Events): the status and a reader of the body as it comes.
    /// Without a time limit it is read until the server ends it.
    pub(crate) fn stream(
        &self,
        path_and_query: &str,
        timeout: Option<Duration>,
    ) -> Result<(u16, Box<dyn Read>), Failure> {
        self.checked()?;
        let url = format!("{}{path_and_query}", self.base);
        let mut request = self.agent.get(&url).header("Accept", "text/event-stream");
        if let Some(key) = &self.key {
            request = request.header("Authorization", &format!("Bearer {key}"));
        }
        let connect = timeout.map_or(CONNECT_TIMEOUT, |t| CONNECT_TIMEOUT.min(t));
        let response = request
            .config()
            .timeout_global(timeout)
            .timeout_connect(Some(connect))
            .build()
            .call()
            .map_err(|e| self.unreachable(&e))?;
        let status = response.status().as_u16();
        Ok((status, Box::new(response.into_body().into_reader())))
    }

    /// GETs a path and reads at most `limit` bytes of the answer.
    pub(crate) fn get(&self, path_and_query: &str, limit: u64) -> Result<Resp, Failure> {
        self.get_within(path_and_query, limit, QUERY_TIMEOUT)
    }

    pub(crate) fn get_within(
        &self,
        path_and_query: &str,
        limit: u64,
        timeout: Duration,
    ) -> Result<Resp, Failure> {
        let response = self.get_response(path_and_query, timeout)?;
        let status = response.status().as_u16();
        let mut body = Vec::new();
        response
            .into_body()
            .into_reader()
            .take(limit.saturating_add(1))
            .read_to_end(&mut body)
            .map_err(|e| {
                Failure::failed(format!("reading the answer from {}: {e}", self.shown()))
            })?;
        let truncated = body.len() as u64 > limit;
        if truncated {
            body.truncate(usize::try_from(limit).unwrap_or(usize::MAX));
        }
        Ok(Resp {
            status,
            body,
            truncated,
        })
    }

    /// GETs a path and copies the whole answer to `out`. Returns the bytes written.
    pub(crate) fn get_to(&self, path_and_query: &str, out: &mut dyn Write) -> Result<u64, Failure> {
        let response = self.get_response(path_and_query, QUERY_TIMEOUT)?;
        let status = response.status().as_u16();
        let mut reader = response.into_body().into_reader();
        if !(200..300).contains(&status) {
            let mut body = Vec::new();
            let _ = reader.take(64 * 1024).read_to_end(&mut body);
            return Err(api_error(&Resp {
                status,
                body,
                truncated: false,
            }));
        }
        std::io::copy(&mut reader, out).map_err(|e| {
            Failure::failed(format!(
                "the export from {} stopped before its end ({e}); what was written is incomplete",
                self.shown()
            ))
        })
    }

    /// Sends a `DELETE` or a bodiless `POST` to an API path (the routes that delete data)
    /// and reads at most 64 KiB of the answer. A delete can take minutes (it may write days
    /// again), so it gets the query time limit.
    pub(crate) fn write(&self, method: &str, path_and_query: &str) -> Result<Resp, Failure> {
        self.checked()?;
        let url = format!("{}{path_and_query}", self.base);
        let auth = self.key.as_ref().map(|k| format!("Bearer {k}"));
        let response = if method == "DELETE" {
            let mut r = self.agent.delete(&url);
            if let Some(a) = &auth {
                r = r.header("Authorization", a);
            }
            r.config()
                .timeout_global(Some(QUERY_TIMEOUT))
                .timeout_connect(Some(CONNECT_TIMEOUT))
                .build()
                .call()
        } else {
            let mut r = self.agent.post(&url);
            if let Some(a) = &auth {
                r = r.header("Authorization", a);
            }
            r.config()
                .timeout_global(Some(QUERY_TIMEOUT))
                .timeout_connect(Some(CONNECT_TIMEOUT))
                .build()
                .send_empty()
        }
        .map_err(|e| self.unreachable(&e))?;
        let status = response.status().as_u16();
        let mut body = Vec::new();
        let _ = response
            .into_body()
            .into_reader()
            .take(64 * 1024)
            .read_to_end(&mut body);
        Ok(Resp {
            status,
            body,
            truncated: false,
        })
    }

    /// POSTs an OTLP/JSON body to `/v1/{signal}`.
    pub(crate) fn post_otlp(&self, signal: &str, body: &[u8]) -> Result<Resp, Failure> {
        self.checked()?;
        let url = format!("{}/v1/{signal}", self.base);
        let mut request = self
            .agent
            .post(&url)
            .header("Content-Type", "application/json");
        if let Some(key) = &self.key {
            request = request.header("Authorization", &format!("Bearer {key}"));
        }
        let response = request
            .config()
            .timeout_global(Some(Duration::from_secs(10)))
            .timeout_connect(Some(CONNECT_TIMEOUT))
            .build()
            .send(body)
            .map_err(|e| self.unreachable(&e))?;
        let status = response.status().as_u16();
        let mut body = Vec::new();
        let _ = response
            .into_body()
            .into_reader()
            .take(64 * 1024)
            .read_to_end(&mut body);
        Ok(Resp {
            status,
            body,
            truncated: false,
        })
    }
}

/// The failure for an answer that is not 2xx: the server's own message, with what to do
/// about missing or wrong keys.
pub(crate) fn api_error(resp: &Resp) -> Failure {
    let message = serde_json::from_slice::<serde_json::Value>(&resp.body)
        .ok()
        .and_then(|v| v["error"]["message"].as_str().map(str::to_owned))
        .unwrap_or_else(|| {
            let text = resp.text();
            text.chars().take(300).collect::<String>().trim().to_owned()
        });
    let hint = match resp.status {
        401 => {
            " Reads need a key here: set QULIGHT_API_KEY to a read key (`qulight key create <project> --scope read`, run by the user)."
        }
        403 => {
            " This key cannot read: reads need a key with scope read or full (`qulight key create <project> --scope read`)."
        }
        _ => "",
    };
    Failure::failed(format!("HTTP {}: {message}.{hint}", resp.status))
}

/// Percent-encodes one query value or path segment (RFC 3986 unreserved characters stay).
pub(crate) fn encode(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for b in text.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(char::from(b));
        } else {
            let _ = write!(out, "%{b:02X}");
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_reserved_characters() {
        assert_eq!(encode("a b/c?d=e&f"), "a%20b%2Fc%3Fd%3De%26f");
        assert_eq!(encode("gpt-4o_x.y~"), "gpt-4o_x.y~");
        assert_eq!(encode("é"), "%C3%A9");
    }

    #[test]
    fn base_drops_a_signal_path() {
        let mut c = Config::with_dir(".".into());
        c.endpoint = "http://127.0.0.1:9/v1/traces".into();
        assert_eq!(Client::new(&c).base, "http://127.0.0.1:9");
        c.endpoint = "https://user:secret@p.example/base".into();
        let client = Client::new(&c);
        assert_eq!(client.base, "https://user:secret@p.example/base");
        assert_eq!(client.shown(), "https://p.example/base");
    }

    #[test]
    fn errors_say_what_to_do() {
        let r = Resp {
            status: 403,
            body: br#"{"error":{"code":"forbidden","message":"key cannot read"}}"#.to_vec(),
            truncated: false,
        };
        let f = api_error(&r);
        assert!(
            f.message.contains("key cannot read") && f.message.contains("scope read"),
            "{}",
            f.message
        );
    }
}
