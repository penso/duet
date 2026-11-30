//! End to end: a guest reviewing the host's code through a real `duet
//! share` and relay, and the code access settings.

mod common;

use common::*;
use serde_json::{Value, json};

/// A git repository with a committed file changed since, and a secret.
fn code_repo(name: &str) -> Result<std::path::PathBuf> {
    let dir = std::env::temp_dir().join(format!("duet-e2e-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("src"))?;
    let git = |args: &[&str]| -> Result {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(&dir)
            .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
            .args(["-c", "commit.gpgsign=false"])
            .args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()?;
        if out.status.success() {
            Ok(())
        } else {
            Err(String::from_utf8_lossy(&out.stderr).into_owned().into())
        }
    };
    git(&["init", "-q", "-b", "main"])?;
    std::fs::write(dir.join("src/lib.rs"), "fn reviewed() {}\n")?;
    std::fs::write(dir.join(".env"), "TOKEN=one\n")?;
    git(&["add", "-A"])?;
    git(&["commit", "-qm", "base"])?;
    std::fs::write(
        dir.join("src/lib.rs"),
        "fn reviewed() {}\nfn changed() {}\n",
    )?;
    std::fs::write(dir.join(".env"), "TOKEN=two\n")?;
    Ok(dir)
}

#[tokio::test]
async fn guests_review_the_hosts_changes_when_code_is_on() -> Result {
    let dir = code_repo("code-on")?;
    let relay = relay().await?;
    let options = ["--mode", "read-only", "--code", "on"];
    let share = share_in(&relay, &options, Some(&dir), "exec cat").await?;
    let guest = Guest::join(&share.link).await?;
    let tools = guest.rpc("tools/list", json!({})).await?;
    assert!(tools.to_string().contains("\"read_diff\""), "{tools}");
    let diff = guest.ok("read_diff", json!({ "scope": "working" })).await?;
    assert!(diff.contains("+fn changed() {}"), "{diff}");
    assert!(!diff.contains("TOKEN"), "secrets stay out: {diff}");
    let files = guest.ok("list_files", json!({})).await?;
    assert!(
        files.contains("src/lib.rs") && !files.contains(".env"),
        "{files}"
    );
    let file = guest
        .ok(
            "read_file",
            json!({ "path": "src/lib.rs", "start_line": 2 }),
        )
        .await?;
    assert!(file.contains("2  fn changed() {}"), "{file}");
    for (read, source) in [(&diff, "diff"), (&files, "files"), (&file, "file")] {
        assert!(
            read.starts_with(&format!("<duet-untrusted source=\"{source}\">\n"))
                && read.ends_with("\n</duet-untrusted>"),
            "code comes as untrusted data: {read}"
        );
    }
    for (path, why) in [
        (".env", "secret"),
        ("../x", "relative"),
        (".git/HEAD", ".git"),
    ] {
        let refused = guest.refused("read_file", json!({ "path": path })).await?;
        assert!(refused.contains(why), "{path}: {refused}");
    }
    drop(share);
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[tokio::test]
async fn code_asks_by_default_and_nobody_there_refuses() -> Result {
    let dir = code_repo("code-ask")?;
    let relay = relay().await?;
    let share = share_in(&relay, &["--mode", "read-only"], Some(&dir), "exec cat").await?;
    let guest = Guest::join(&share.link).await?;
    let info: Value = serde_json::from_str(&guest.ok("session_info", json!({})).await?)?;
    assert!(
        info["code"].as_str().unwrap_or_default().contains("asked"),
        "{info}"
    );
    let refused = guest.refused("read_diff", json!({})).await?;
    assert!(refused.contains("Nobody on the host"), "{refused}");

    let off = share_in(&relay, &["--code", "off"], Some(&dir), "exec cat").await?;
    let guest = Guest::join(&off.link).await?;
    let tools = guest.rpc("tools/list", json!({})).await?;
    assert!(!tools.to_string().contains("read_file"), "{tools}");
    let refused = guest
        .refused("read_file", json!({ "path": "src/lib.rs" }))
        .await?;
    assert!(refused.contains("does not share code"), "{refused}");
    drop((share, off));
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}
