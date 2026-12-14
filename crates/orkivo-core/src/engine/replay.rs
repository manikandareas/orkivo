//! Test-only replay of a recorded transcript in T3 Code's shape: the fake CLI checks each frame
//! the client sends against an `expect_outbound` line and plays back `emit_inbound` lines.
//! In an expected frame the string `"<any>"` matches any value.
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream};
use tokio::task::JoinHandle;

pub struct Server(JoinHandle<Result<(), String>>);

impl Server {
    /// Waits for the whole transcript to play; panics with the first mismatch.
    pub async fn finish(self) {
        if let Err(e) = self.0.await.expect("replay task panicked") {
            panic!("replay: {e}");
        }
    }
}

/// Returns the client's read and write ends and the fake CLI playing `transcript`.
pub fn serve(transcript: &'static str) -> (DuplexStream, DuplexStream, Server) {
    let (client_read, mut server_write) = tokio::io::duplex(1 << 20);
    let (server_read, client_write) = tokio::io::duplex(1 << 20);
    let task = tokio::spawn(async move {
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
                    let sent = lines
                        .next_line()
                        .await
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
                    let mut out = entry["frame"].to_string();
                    out.push('\n');
                    server_write
                        .write_all(out.as_bytes())
                        .await
                        .map_err(|e| e.to_string())?;
                }
                _ => {} // transcript_start, runtime_exit, notes
            }
        }
        Ok(())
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
    use super::matches;
    use serde_json::json;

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
