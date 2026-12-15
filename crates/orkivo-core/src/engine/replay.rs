//! Test-only replay of a recorded transcript in T3 Code's shape: the fake CLI checks each frame
//! the client sends against an `expect_outbound` line and plays back `emit_inbound` lines.
//! In an expected frame the string `"<any>"` matches any value.
use serde_json::Value;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream, Lines};
use tokio::task::JoinHandle;
use tokio::time::timeout;

/// How long an `expect_outbound` waits for the client's frame.
const FRAME_WAIT: Duration = Duration::from_secs(10);
/// How long `finish` watches for a frame the transcript did not expect.
const EXTRA_WAIT: Duration = Duration::from_millis(200);

/// What the client sent, and the CLI's write end, kept open while `finish` looks for more.
type Ends = (Lines<BufReader<DuplexStream>>, Option<DuplexStream>);

pub struct Server(JoinHandle<Result<Ends, String>>);

impl Server {
    /// Waits for the whole transcript to play, then checks the client sent nothing more;
    /// panics with the first mismatch.
    pub async fn finish(self) {
        let (mut sent, _open) = match self.0.await.expect("replay task panicked") {
            Ok(ends) => ends,
            Err(e) => panic!("replay: {e}"),
        };
        // shortcut: a frame sent later than EXTRA_WAIT after the transcript ends goes unseen.
        if let Ok(Ok(Some(extra))) = timeout(EXTRA_WAIT, sent.next_line()).await {
            panic!("replay: the client sent a frame after the transcript ended: {extra}");
        }
    }
}

/// Returns the client's read and write ends and the fake CLI playing `transcript`.
/// `runtime_exit` closes the fake CLI's output there; otherwise it stays connected until `finish`.
pub fn serve(transcript: &'static str) -> (DuplexStream, DuplexStream, Server) {
    let (client_read, server_write) = tokio::io::duplex(1 << 20);
    let (server_read, client_write) = tokio::io::duplex(1 << 20);
    let task = tokio::spawn(async move {
        let mut out = Some(server_write);
        let mut lines = BufReader::new(server_read).lines();
        for (n, line) in transcript
            .lines()
            .enumerate()
            .filter(|(_, l)| !l.trim().is_empty())
        {
            let entry: Value =
                serde_json::from_str(line).map_err(|e| format!("line {}: {e}", n + 1))?;
            match entry["type"].as_str() {
                Some("expect_outbound") => {
                    let sent = timeout(FRAME_WAIT, lines.next_line())
                        .await
                        .map_err(|_| format!("line {}: client sent nothing in time", n + 1))?
                        .ok()
                        .flatten()
                        .ok_or_else(|| format!("line {}: client sent nothing", n + 1))?;
                    let sent: Value = serde_json::from_str(&sent).map_err(|e| e.to_string())?;
                    if !matches(&entry["frame"], &sent) {
                        return Err(format!(
                            "line {}: expected {}\n   got {sent}",
                            n + 1,
                            entry["frame"]
                        ));
                    }
                }
                Some("emit_inbound") => {
                    let mut frame = entry["frame"].to_string();
                    frame.push('\n');
                    out.as_mut()
                        .ok_or_else(|| format!("line {}: emitted after runtime_exit", n + 1))?
                        .write_all(frame.as_bytes())
                        .await
                        .map_err(|e| e.to_string())?;
                }
                Some("runtime_exit") => out = None,
                Some("transcript_start") => {}
                other => return Err(format!("line {}: unknown entry type {other:?}", n + 1)),
            }
        }
        // Still connected: a client that saw the CLI end would not send what it should not.
        Ok((lines, out))
    });
    (client_read, client_write, Server(task))
}

fn matches(expected: &Value, actual: &Value) -> bool {
    match (expected, actual) {
        (Value::String(s), _) if s == "<any>" => true,
        (Value::Object(e), Value::Object(a)) => {
            e.len() == a.len()
                && e.iter()
                    .all(|(k, v)| a.get(k).is_some_and(|x| matches(v, x)))
        }
        (Value::Array(e), Value::Array(a)) => {
            e.len() == a.len() && e.iter().zip(a).all(|(e, a)| matches(e, a))
        }
        _ => expected == actual,
    }
}

#[cfg(test)]
mod tests {
    use super::{matches, serve};
    use serde_json::json;
    use tokio::io::AsyncWriteExt;

    const ONE: &str = r#"{"type":"expect_outbound","frame":{"m":1}}"#;

    #[tokio::test]
    #[should_panic(expected = "after the transcript ended")]
    async fn a_frame_the_transcript_did_not_expect_fails() {
        let (_read, mut write, server) = serve(ONE);
        write.write_all(b"{\"m\":1}\n{\"m\":2}\n").await.unwrap();
        server.finish().await;
    }

    #[tokio::test]
    #[should_panic(expected = "unknown entry type")]
    async fn a_misspelled_entry_fails() {
        let (_read, _write, server) = serve(r#"{"type":"expect_outbund","frame":{}}"#);
        server.finish().await;
    }

    #[tokio::test(start_paused = true)]
    #[should_panic(expected = "nothing in time")]
    async fn a_frame_that_never_comes_fails_instead_of_hanging() {
        let (_read, _write, server) = serve(ONE);
        server.finish().await;
    }

    #[test]
    fn any_matches_one_value_and_objects_must_have_the_same_keys() {
        assert!(matches(
            &json!({"id": "<any>", "m": 1}),
            &json!({"id": 7, "m": 1})
        ));
        assert!(!matches(&json!({"m": 1}), &json!({"m": 1, "extra": 2})));
        assert!(!matches(&json!([1, 2]), &json!([1])));
        assert!(!matches(&json!("a"), &json!("b")));
    }
}
