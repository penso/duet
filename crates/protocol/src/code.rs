//! Code access: guests reading the host's repository, read-only.
//!
//! The host decides every read (`CodeAccess::decide`), and serves it from
//! its own disk; the relay only forwards [`CodeCall`]s and their
//! [`CodeResult`]s. See `docs/design.md`, "Code access".

use std::str::FromStr;

use serde::{Deserialize, Serialize};

/// Whether guests may read the code of the shared session's repository.
/// Set per share; the default on the wire is `Off`, so a host that never
/// says otherwise (an older one) is never asked for code.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CodeAccess {
    /// No guest reads code.
    #[default]
    Off,
    /// The person is asked the first time each guest reads code; the
    /// answer holds for that guest for the share.
    Ask,
    /// Every guest may read code.
    On,
}

#[derive(Debug, thiserror::Error)]
#[error("unknown code access `{0}`, expected off, ask, or on")]
pub struct UnknownCodeAccess(String);

impl CodeAccess {
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Ask => "ask",
            Self::On => "on",
        }
    }

    /// Whether a guest's code read goes ahead, given what the person
    /// answered for that guest so far (`None`: never asked).
    #[must_use]
    pub fn decide(self, answered: Option<bool>) -> CodeDecision {
        match (self, answered) {
            (Self::Off, _) | (Self::Ask, Some(false)) => CodeDecision::Deny,
            (Self::On, _) | (Self::Ask, Some(true)) => CodeDecision::Allow,
            (Self::Ask, None) => CodeDecision::Ask,
        }
    }
}

impl std::fmt::Display for CodeAccess {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.name())
    }
}

impl FromStr for CodeAccess {
    type Err = UnknownCodeAccess;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "off" => Ok(Self::Off),
            "ask" => Ok(Self::Ask),
            "on" => Ok(Self::On),
            other => Err(UnknownCodeAccess(other.to_owned())),
        }
    }
}

/// What [`CodeAccess::decide`] says about one read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CodeDecision {
    Allow,
    Deny,
    /// Ask the person first.
    Ask,
}

/// Which changes `read_diff` shows.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiffScope {
    /// Uncommitted changes, staged or not, against `HEAD`.
    Working,
    /// Commits on this branch since it left its base branch.
    Branch,
    /// Both: the branch's commits and uncommitted changes, against the
    /// base.
    #[default]
    All,
}

/// A guest's code read, as the relay forwards it to the host.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "tool", rename_all = "snake_case", deny_unknown_fields)]
pub enum CodeCall {
    ReadDiff {
        #[serde(default)]
        scope: DiffScope,
        /// Byte offset into the diff, from a previous page's `next_offset`.
        #[serde(default)]
        offset: u64,
    },
    ListFiles {
        /// Only paths under this directory, relative to the repository.
        #[serde(default)]
        under: Option<String>,
        /// Entries to skip, from a previous page.
        #[serde(default)]
        offset: u64,
    },
    ReadFile {
        path: String,
        /// First line, from 1.
        #[serde(default)]
        start_line: Option<u64>,
        /// Last line, inclusive.
        #[serde(default)]
        end_line: Option<u64>,
    },
}

impl CodeCall {
    /// The path a call names, for the audit log: never content.
    #[must_use]
    pub fn path(&self) -> Option<&str> {
        match self {
            Self::ReadDiff { .. } => None,
            Self::ListFiles { under, .. } => under.as_deref(),
            Self::ReadFile { path, .. } => Some(path),
        }
    }
}

/// The host's answer to a [`CodeCall`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "result", rename_all = "snake_case")]
pub enum CodeResult {
    Ok {
        text: String,
    },
    /// Refused or failed; `message` says why, for the guest.
    Error {
        message: String,
    },
}

/// Largest text a host sends in one [`CodeResult`], well under a frame.
pub const MAX_CODE_PAGE: usize = 64 * 1024;

/// Whether a path, relative to the repository, looks like it holds a
/// secret: `.env` files, keys and certificates, credential stores. Such
/// paths are never read, listed, or diffed, whatever the access.
#[must_use]
pub fn is_secret_path(path: &str) -> bool {
    path.split(['/', '\\']).any(is_secret_name)
}

fn is_secret_name(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    const EXACT: &[&str] = &[
        ".netrc",
        ".npmrc",
        ".pypirc",
        ".pgpass",
        ".htpasswd",
        ".git-credentials",
        ".dockercfg",
        ".docker",
        ".dev.vars",
        ".s3cfg",
        ".boto",
        ".my.cnf",
        ".mylogin.cnf",
        ".ssh",
        ".gnupg",
        ".aws",
        ".kube",
        "kubeconfig",
    ];
    const EXTENSIONS: &[&str] = &[
        ".pem",
        ".key",
        ".p8",
        ".p12",
        ".pfx",
        ".jks",
        ".keystore",
        ".der",
        ".crt",
        ".cer",
        ".asc",
        ".gpg",
        ".age",
        ".kdbx",
        ".ovpn",
        ".ppk",
        ".tfstate",
        ".tfstate.backup",
        ".tfvars",
    ];
    const WORDS: &[&str] = &["key", "secret", "credential", "password", "passwd"];
    // Private keys, also as copies (`id_rsa.bak`); `.pub` is the public half.
    const KEYS: &[&str] = &["id_rsa", "id_dsa", "id_ecdsa", "id_ed25519"];
    // Cloud service account keys (`service-account.json`, `gcp-sa-key.json`
    // is caught by "key").
    const ACCOUNTS: &[&str] = &["service-account", "service_account", "serviceaccount"];
    name.starts_with(".env")
        || (KEYS.iter().any(|key| name.starts_with(key)) && !name.ends_with(".pub"))
        || (ACCOUNTS.iter().any(|word| name.contains(word)) && !is_source(&name))
        || EXACT.contains(&name.as_str())
        || EXTENSIONS.iter().any(|ext| name.ends_with(ext))
        || WORDS.iter().any(|word| name.contains(word))
        || (name.contains("token") && !is_source(&name))
}

/// Whether a name is source code or docs, by extension: `token.rs` or
/// `tokenizer.py` is code about tokens, while `token.json`, `.vault-token`,
/// or `gh_token` holds one.
fn is_source(name: &str) -> bool {
    const SOURCE: &[&str] = &[
        "rs", "go", "py", "rb", "js", "mjs", "cjs", "ts", "tsx", "jsx", "java", "kt", "kts",
        "scala", "swift", "m", "mm", "c", "h", "cc", "cpp", "hpp", "cs", "fs", "php", "lua", "ex",
        "exs", "erl", "hs", "ml", "clj", "dart", "zig", "nim", "vue", "svelte", "md", "rst",
        "html", "css", "scss",
    ];
    name.rsplit_once('.')
        .is_some_and(|(stem, ext)| !stem.is_empty() && SOURCE.contains(&ext))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn access_decides_per_guest_answer() {
        assert_eq!(CodeAccess::Off.decide(Some(true)), CodeDecision::Deny);
        assert_eq!(CodeAccess::On.decide(None), CodeDecision::Allow);
        assert_eq!(CodeAccess::Ask.decide(None), CodeDecision::Ask);
        assert_eq!(CodeAccess::Ask.decide(Some(true)), CodeDecision::Allow);
        assert_eq!(CodeAccess::Ask.decide(Some(false)), CodeDecision::Deny);
        assert_eq!(CodeAccess::default(), CodeAccess::Off, "default deny");
        assert_eq!("ask".parse::<CodeAccess>().ok(), Some(CodeAccess::Ask));
        assert!("yes".parse::<CodeAccess>().is_err());
    }

    #[test]
    fn secret_looking_paths_are_refused() {
        for path in [
            ".env",
            ".env.local",
            "config/.ENV.production",
            "certs/server.pem",
            "deploy/tls.key",
            "src/api_key.rs",
            "keys/readme.md",
            "aws/credentials",
            "home/.ssh/config",
            "id_ed25519",
            "a\\secrets\\b.txt",
            "db/password.txt",
            "token.json",
            "deploy/token.txt",
            ".vault-token",
            "home/gh_token",
            "auth/TOKEN",
            "infra/terraform.tfstate",
            "infra/terraform.tfstate.backup",
            "infra/prod.tfvars",
            "ops/kubeconfig",
            "home/.kube/config",
            "putty/server.ppk",
            ".docker/config.json",
            "gcp/service-account.json",
            "gcp/my_service_account.json",
            ".dev.vars",
            ".s3cfg",
            ".my.cnf",
            ".mylogin.cnf",
            ".boto",
            "id_rsa.bak",
            "home/id_ed25519.old",
            "AuthKey_ABC123.p8",
        ] {
            assert!(is_secret_path(path), "{path}");
        }
        for path in [
            "src/main.rs",
            "README.md",
            "docs/design.md",
            "Cargo.toml",
            "crates/relay/src/token.rs",
            "src/tokenizer.py",
            "docs/tokens.md",
            "home/.ssh-notes.md",
            "id_rsa.pub",
            "src/service_account.rs",
        ] {
            assert!(!is_secret_path(path), "{path}");
        }
    }

    #[test]
    fn calls_round_trip_and_name_paths_only() -> Result<(), serde_json::Error> {
        let call = CodeCall::ReadFile {
            path: "src/lib.rs".into(),
            start_line: Some(3),
            end_line: None,
        };
        let json = serde_json::to_string(&call)?;
        assert!(json.contains(r#""tool":"read_file""#), "{json}");
        assert_eq!(serde_json::from_str::<CodeCall>(&json)?, call);
        assert_eq!(call.path(), Some("src/lib.rs"));
        let diff: CodeCall = serde_json::from_str(r#"{"tool":"read_diff"}"#)?;
        assert_eq!(
            diff,
            CodeCall::ReadDiff {
                scope: DiffScope::All,
                offset: 0
            }
        );
        assert_eq!(diff.path(), None);
        let extra = r#"{"tool":"read_file","path":"a","mode":1}"#;
        assert!(serde_json::from_str::<CodeCall>(extra).is_err());
        Ok(())
    }
}
