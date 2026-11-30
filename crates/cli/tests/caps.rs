//! End to end: caps on what guests cost, with the real `duet` binary. The
//! rest of their coverage drives the host in-process (`host::tests::usage`,
//! `usage::tests`); here, what only the command line decides.

mod common;

use common::*;

/// A cap needs a session that reports usage: `duet share` of anything but
/// Claude Code refuses one before sharing anything.
#[tokio::test]
async fn caps_on_an_unmeasured_agent_are_refused() -> Result {
    let output = duet()
        .args([
            "share",
            "--guest-max-tokens",
            "5000",
            "--relay",
            "http://127.0.0.1:9",
        ])
        .args(["--", "sh", "-c", "true"])
        .output()
        .await?;
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("guest caps need a session that reports usage"),
        "{stderr}"
    );
    Ok(())
}
