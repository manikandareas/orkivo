//! Records a replay fixture (docs/provider-engine.md §11) by hand: starts a CLI through
//! `engine::wire`, sends each JSON line typed on stdin, prints each JSON line the CLI writes,
//! and saves both in the `expect_outbound` / `emit_inbound` shape `engine::replay` plays.
//!
//!   cargo run -p orkivo-core --example record_transcript -- out.ndjson codex app-server
//!
//! A real turn uses the account's quota. The file holds prompts, replies, paths and account
//! details: replace personal data before committing it.
use orkivo_core::engine::wire;
use std::io::BufRead;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let usage = "usage: record_transcript <out.ndjson> <program> [args…]";
    let out = args.next().ok_or(usage)?;
    let program = args.next().ok_or(usage)?;
    let spec = wire::Spec {
        program: program.into(),
        args: args.collect(),
        cwd: std::env::current_dir()?,
        env: vec![],
        env_remove: vec![],
        registry: None,
    };
    let recorder = wire::Recorder::create(out.as_ref())?;
    let (process, outbox, mut inbound) = wire::spawn(&spec, Some(recorder))?;
    eprintln!("recording to {out}; type one JSON frame per line, Ctrl-D to stop");
    let printer = tokio::spawn(async move {
        while let Some(frame) = inbound.recv().await {
            println!("{frame}");
        }
    });
    // Typed lines come from a plain thread: stdin blocks.
    let (tx, mut typed) = tokio::sync::mpsc::channel::<String>(16);
    std::thread::spawn(move || {
        for line in std::io::stdin().lock().lines().map_while(Result::ok) {
            if tx.blocking_send(line).is_err() {
                break;
            }
        }
    });
    while let Some(line) = typed.recv().await {
        match serde_json::from_str(&line) {
            Ok(frame) => outbox.send(frame).await?,
            Err(e) => eprintln!("not JSON, not sent: {e}"),
        }
    }
    process.shutdown().await;
    printer.abort();
    Ok(())
}
