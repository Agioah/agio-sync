use chrono::{SecondsFormat, Utc};
use rand::RngCore;
use serde::Serialize;
use serde_json::Value;
use std::io::{self, Write};
use std::sync::{Arc, Mutex, MutexGuard};

/// W3C Trace Context identifiers (`traceId`: 32 hex chars, `spanId`: 16 hex chars).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TraceContext {
    pub trace_id: String,
    pub span_id: String,
}

impl TraceContext {
    /// Generates a new root trace context with random non-zero IDs.
    pub fn new() -> Self {
        Self {
            trace_id: random_hex_non_zero::<16>(),
            span_id: random_hex_non_zero::<8>(),
        }
    }

    /// Creates a child span preserving `trace_id` and generating a fresh `span_id`.
    pub fn child_span(&self) -> Self {
        Self {
            trace_id: self.trace_id.clone(),
            span_id: random_hex_non_zero::<8>(),
        }
    }

    /// Formats the W3C `traceparent` header value (`00-<traceId>-<spanId>-01`).
    pub fn traceparent(&self) -> String {
        format!("00-{}-{}-01", self.trace_id, self.span_id)
    }
}

impl Default for TraceContext {
    fn default() -> Self {
        Self::new()
    }
}

fn random_hex_non_zero<const N: usize>() -> String {
    let mut bytes = [0u8; N];
    let mut rng = rand::thread_rng();
    loop {
        rng.fill_bytes(&mut bytes);
        if bytes.iter().any(|&b| b != 0) {
            break;
        }
    }
    encode_lower_hex(&bytes)
}

fn encode_lower_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum LogLevel {
    Debug,
    Info,
    Warn,
    Error,
}

#[derive(Debug, Serialize)]
struct LogRecord<'a> {
    at: String,
    level: LogLevel,
    module: &'a str,
    message: String,
    trace_id: &'a str,
    span_id: &'a str,
    duration_ms: u64,
    context: Value,
}

/// Thread-safe structured JSON logger that writes one JSON line per event and redacts secrets.
///
/// A line the sink refuses (a full disk, a closed file, a poisoned lock) is not lost: it goes to the fallback, which
/// is stderr, after a notice that says why. Only when stderr fails too is the line dropped, and nothing is left to
/// report it to.
#[derive(Clone)]
pub struct Logger {
    sink: Arc<Mutex<Box<dyn Write + Send>>>,
    fallback: Arc<Mutex<Box<dyn Write + Send>>>,
    secrets: Arc<Mutex<Vec<String>>>,
}

impl Logger {
    /// Creates a logger writing structured JSON lines to `stdout` (the CLI). A GUI app has no stdout in a release
    /// build: it logs to a file, see [`Logger::with_writer`].
    pub fn stdout() -> Self {
        Self::with_writer(Box::new(std::io::stdout()))
    }

    /// Creates a logger writing structured JSON lines to `stderr`.
    pub fn stderr() -> Self {
        Self::with_writer(Box::new(std::io::stderr()))
    }

    /// Creates a logger writing structured JSON lines to a custom `Write` sink, such as a log file or a test buffer.
    /// Lines the sink refuses fall back to stderr.
    pub fn with_writer(writer: Box<dyn Write + Send>) -> Self {
        Self {
            sink: Arc::new(Mutex::new(writer)),
            fallback: Arc::new(Mutex::new(Box::new(io::stderr()))),
            secrets: Arc::new(Mutex::new(Vec::new())),
        }
    }

    /// Registers a sensitive value to be scrubbed if it ever appears in messages or context.
    pub fn register_secret(&self, secret: &str) {
        let trimmed = secret.trim();
        if trimmed.is_empty() {
            return;
        }
        let mut guard = lock_recovering(&self.secrets);
        if !guard.iter().any(|existing| existing == trimmed) {
            guard.push(trimmed.to_owned());
        }
    }

    /// The registered secrets. A poisoned lock is recovered, never read as an empty list: an empty list would let a
    /// secret through unredacted.
    fn registered_secrets(&self) -> Vec<String> {
        lock_recovering(&self.secrets).clone()
    }

    /// Writes one complete line to the sink. A refused line goes to the fallback with a notice of the reason.
    fn emit(&self, line: &str) {
        let outcome = match self.sink.lock() {
            Ok(mut sink) => sink.write_all(line.as_bytes()).and_then(|()| sink.flush()),
            Err(_) => Err(io::Error::other("the log sink lock is poisoned")),
        };
        let Err(err) = outcome else {
            return;
        };
        let notice = serde_json::json!({
            "at": Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
            "level": "error",
            "module": "logger",
            "message": "log_sink_failed",
            "trace_id": "",
            "span_id": "",
            "duration_ms": 0,
            "context": { "error": err.to_string() },
        });
        self.write_fallback(&format!("{notice}\n"));
        self.write_fallback(line);
    }

    fn write_fallback(&self, line: &str) {
        let mut fallback = lock_recovering(&self.fallback);
        // Last resort: when stderr fails as well, there is nowhere left to report it.
        let _ = fallback.write_all(line.as_bytes());
        let _ = fallback.flush();
    }

    pub fn log(
        &self,
        level: LogLevel,
        module: &str,
        message: &str,
        trace: &TraceContext,
        duration_ms: u64,
        context: Value,
    ) {
        let secrets = self.registered_secrets();

        let sanitized_message = redact_string(message, &secrets);
        let sanitized_context = redact_value(context, &secrets);

        let record = LogRecord {
            at: Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
            level,
            module,
            message: sanitized_message,
            trace_id: &trace.trace_id,
            span_id: &trace.span_id,
            duration_ms,
            context: sanitized_context,
        };

        match serde_json::to_string(&record) {
            Ok(mut line) => {
                line.push('\n');
                self.emit(&line);
            }
            Err(err) => self.emit(&format!(
                "{}\n",
                serde_json::json!({
                    "at": Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
                    "level": "error",
                    "module": "logger",
                    "message": "log_serialize_failed",
                    "trace_id": trace.trace_id,
                    "span_id": trace.span_id,
                    "duration_ms": duration_ms,
                    "context": { "error": err.to_string(), "event": message },
                })
            )),
        }
    }

    pub fn debug(
        &self,
        module: &str,
        message: &str,
        trace: &TraceContext,
        duration_ms: u64,
        context: Value,
    ) {
        self.log(
            LogLevel::Debug,
            module,
            message,
            trace,
            duration_ms,
            context,
        );
    }

    pub fn info(
        &self,
        module: &str,
        message: &str,
        trace: &TraceContext,
        duration_ms: u64,
        context: Value,
    ) {
        self.log(LogLevel::Info, module, message, trace, duration_ms, context);
    }

    pub fn warn(
        &self,
        module: &str,
        message: &str,
        trace: &TraceContext,
        duration_ms: u64,
        context: Value,
    ) {
        self.log(LogLevel::Warn, module, message, trace, duration_ms, context);
    }

    pub fn error(
        &self,
        module: &str,
        message: &str,
        trace: &TraceContext,
        duration_ms: u64,
        context: Value,
    ) {
        self.log(
            LogLevel::Error,
            module,
            message,
            trace,
            duration_ms,
            context,
        );
    }
}

/// Locks a mutex, recovering the value of a poisoned one. The guarded data here is a plain list or writer that stays
/// valid after a panic elsewhere, so the recovered value is used rather than dropped.
fn lock_recovering<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn redact_string(input: &str, secrets: &[String]) -> String {
    let mut out = input.to_owned();
    for secret in secrets {
        if !secret.is_empty() && out.contains(secret) {
            out = out.replace(secret, "[REDACTED]");
        }
    }
    redact_bearer_header(&out)
}

fn redact_bearer_header(input: &str) -> String {
    let lower = input.to_ascii_lowercase();
    let needle = "bearer ";
    let Some(idx) = lower.find(needle) else {
        return input.to_owned();
    };
    let prefix_end = idx + needle.len();
    let rest = &input[prefix_end..];
    let token_len = rest
        .find(|c: char| c.is_whitespace() || c == '"' || c == '\'' || c == ',')
        .unwrap_or(rest.len());
    if token_len == 0 {
        return input.to_owned();
    }
    let mut out = String::with_capacity(input.len());
    out.push_str(&input[..prefix_end]);
    out.push_str("[REDACTED]");
    out.push_str(&redact_bearer_header(&rest[token_len..]));
    out
}

/// Keys whose values are never written to a log line, whatever they contain.
const SENSITIVE_KEYS: [&str; 8] = [
    "authorization",
    "api_token",
    "token",
    "access_token",
    "private_key",
    "signature",
    "secret",
    "password",
];

fn redact_value(value: Value, secrets: &[String]) -> Value {
    match value {
        Value::String(s) => Value::String(redact_string(&s, secrets)),
        Value::Array(items) => Value::Array(
            items
                .into_iter()
                .map(|v| redact_value(v, secrets))
                .collect(),
        ),
        Value::Object(map) => {
            let mut out = serde_json::Map::with_capacity(map.len());
            for (k, v) in map {
                let lower_key = k.to_ascii_lowercase();
                if SENSITIVE_KEYS.contains(&lower_key.as_str()) {
                    out.insert(k, Value::String("[REDACTED]".to_owned()));
                } else {
                    out.insert(k, redact_value(v, secrets));
                }
            }
            Value::Object(out)
        }
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io;

    struct SharedBuffer(Arc<Mutex<Vec<u8>>>);

    impl Write for SharedBuffer {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0
                .lock()
                .map_err(|_| io::Error::other("mutex poisoned"))?
                .extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn traceparent_matches_w3c_format() {
        let trace = TraceContext::new();
        let header = trace.traceparent();
        let parts: Vec<&str> = header.split('-').collect();
        assert_eq!(parts.len(), 4);
        assert_eq!(parts[0], "00");
        assert_eq!(parts[1].len(), 32);
        assert_eq!(parts[2].len(), 16);
        assert_eq!(parts[3], "01");
        assert!(parts[1]
            .chars()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()));
        assert!(parts[2]
            .chars()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()));
    }

    #[test]
    fn logger_redacts_registered_secrets_and_bearer_headers() {
        let buf = Arc::new(Mutex::new(Vec::new()));
        let logger = Logger::with_writer(Box::new(SharedBuffer(Arc::clone(&buf))));
        logger.register_secret("super-secret-device-token");

        let trace = TraceContext::new();
        logger.error(
            "api",
            "failed request with super-secret-device-token and Authorization: Bearer another-token-xyz",
            &trace,
            12,
            serde_json::json!({
                "authorization": "Bearer super-secret-device-token",
                "nested": {
                    "note": "leaked super-secret-device-token here"
                }
            }),
        );

        let raw = String::from_utf8(buf.lock().expect("lock").clone()).expect("utf8");
        assert!(!raw.contains("super-secret-device-token"));
        assert!(!raw.contains("another-token-xyz"));
        assert!(raw.contains("[REDACTED]"));

        let parsed: Value = serde_json::from_str(raw.trim()).expect("valid json log");
        assert_eq!(parsed["level"], "error");
        assert_eq!(parsed["module"], "api");
        assert_eq!(parsed["trace_id"], trace.trace_id);
        assert_eq!(parsed["span_id"], trace.span_id);
        assert_eq!(parsed["duration_ms"], 12);
    }

    #[test]
    fn a_poisoned_secrets_lock_still_redacts_registered_secrets() {
        let buf = Arc::new(Mutex::new(Vec::new()));
        let logger = Logger::with_writer(Box::new(SharedBuffer(Arc::clone(&buf))));
        logger.register_secret("poisoned-lock-token");

        let secrets = Arc::clone(&logger.secrets);
        let _ = std::thread::spawn(move || {
            let _guard = secrets.lock().expect("lock");
            panic!("poison the secrets lock for the test");
        })
        .join();
        assert!(logger.secrets.is_poisoned());

        logger.info(
            "api",
            "request used poisoned-lock-token",
            &TraceContext::new(),
            0,
            serde_json::json!({}),
        );
        let raw = String::from_utf8(buf.lock().expect("lock").clone()).expect("utf8");
        assert!(!raw.contains("poisoned-lock-token"), "{raw}");
        assert!(raw.contains("[REDACTED]"));
    }

    #[test]
    fn a_refused_line_falls_back_to_stderr_with_a_notice() {
        struct Refusing;

        impl Write for Refusing {
            fn write(&mut self, _buf: &[u8]) -> io::Result<usize> {
                Err(io::Error::other("disk full"))
            }

            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let fallback = Arc::new(Mutex::new(Vec::new()));
        let logger = Logger {
            sink: Arc::new(Mutex::new(Box::new(Refusing))),
            fallback: Arc::new(Mutex::new(Box::new(SharedBuffer(Arc::clone(&fallback))))),
            secrets: Arc::new(Mutex::new(Vec::new())),
        };
        logger.register_secret("fallback-secret");
        logger.warn(
            "history",
            "wrote with fallback-secret",
            &TraceContext::new(),
            5,
            serde_json::json!({}),
        );

        let raw = String::from_utf8(fallback.lock().expect("lock").clone()).expect("utf8");
        assert!(raw.contains("log_sink_failed"), "{raw}");
        assert!(raw.contains("disk full"), "{raw}");
        assert!(raw.contains("wrote with [REDACTED]"), "{raw}");
        assert!(!raw.contains("fallback-secret"), "{raw}");
    }

    #[test]
    fn logger_redacts_device_key_material_and_tokens_in_context() {
        let buf = Arc::new(Mutex::new(Vec::new()));
        let logger = Logger::with_writer(Box::new(SharedBuffer(Arc::clone(&buf))));
        let trace = TraceContext::new();
        logger.info(
            "device",
            "token_requested",
            &trace,
            3,
            serde_json::json!({
                "private_key": "seed-material-AAAA",
                "signature": "c2lnbmF0dXJl",
                "access_token": "agd.live.token",
                "api_token": "ag_api_value",
                "password": "hunter2",
                "device_id": "7",
                "headers": { "Authorization": "Bearer agd.live.token" }
            }),
        );

        let raw = String::from_utf8(buf.lock().expect("lock").clone()).expect("utf8");
        for leaked in [
            "seed-material-AAAA",
            "c2lnbmF0dXJl",
            "agd.live.token",
            "ag_api_value",
            "hunter2",
        ] {
            assert!(!raw.contains(leaked), "{leaked} must not reach the log");
        }
        let parsed: Value = serde_json::from_str(raw.trim()).expect("valid json log");
        assert_eq!(parsed["context"]["private_key"], "[REDACTED]");
        assert_eq!(parsed["context"]["device_id"], "7", "ids are not secrets");
    }
}
