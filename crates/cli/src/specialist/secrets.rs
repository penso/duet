//! What never leaves for a specialist: files named like secrets, and text
//! holding a credential duet can recognise. Checks are deliberately
//! conservative (well-known token shapes and private keys), so a hit is
//! almost always real; the person still reviews everything sent.

use std::path::{Component, Path};

/// Directories whose files are secrets wherever they sit.
const SECRET_DIRS: [&str; 5] = [".ssh", ".aws", ".gnupg", ".docker", ".kube"];

/// File names that hold credentials, matched exactly (lowercase).
const SECRET_FILES: [&str; 9] = [
    ".netrc",
    ".npmrc",
    ".pypirc",
    ".git-credentials",
    ".htpasswd",
    "id_rsa",
    "id_dsa",
    "id_ecdsa",
    "id_ed25519",
];

/// Extensions of keys and keystores (lowercase).
const SECRET_EXTENSIONS: [&str; 8] = ["pem", "key", "p12", "pfx", "jks", "keystore", "asc", "kdbx"];

/// Why a file must not be sent, from its path alone.
pub(crate) fn secret_path(path: &Path) -> Option<&'static str> {
    let in_secret_dir = path.components().any(|part| match part {
        // Lowercased: macOS file systems ignore case, so `.SSH` is `.ssh`.
        Component::Normal(name) => {
            SECRET_DIRS.contains(&name.to_string_lossy().to_lowercase().as_str())
        },
        _ => false,
    });
    if in_secret_dir {
        return Some("it is in a credentials directory");
    }
    let name = path.file_name()?.to_string_lossy().to_lowercase();
    let template = [".example", ".sample", ".template", ".dist"]
        .iter()
        .any(|suffix| name.ends_with(suffix));
    if (name == ".env" || name.starts_with(".env.")) && !template {
        return Some("it is an environment file");
    }
    if SECRET_FILES.contains(&name.as_str()) || name.starts_with("id_rsa") {
        return Some("it is a credentials file");
    }
    if name.starts_with("credentials") || name.starts_with("secrets.") {
        return Some("it is named like a credentials file");
    }
    let extension = Path::new(&name)
        .extension()
        .map(|ext| ext.to_string_lossy().into_owned())
        .unwrap_or_default();
    SECRET_EXTENSIONS
        .contains(&extension.as_str())
        .then_some("it is a key or keystore")
}

/// Token prefixes, what they are, and how many token characters must
/// follow for a match.
const TOKENS: [(&str, &str, usize); 18] = [
    ("AKIA", "an AWS access key", 16),
    ("ASIA", "an AWS access key", 16),
    ("ghp_", "a GitHub token", 30),
    ("gho_", "a GitHub token", 30),
    ("ghu_", "a GitHub token", 30),
    ("ghs_", "a GitHub token", 30),
    ("ghr_", "a GitHub token", 30),
    ("github_pat_", "a GitHub token", 30),
    ("glpat-", "a GitLab token", 20),
    ("sk-ant-", "an Anthropic API key", 30),
    ("sk-proj-", "an OpenAI API key", 30),
    ("sk-svcacct-", "an OpenAI API key", 30),
    ("sk-admin-", "an OpenAI API key", 30),
    ("xoxb-", "a Slack token", 20),
    ("xoxp-", "a Slack token", 20),
    ("AIza", "a Google API key", 35),
    ("npm_", "an npm token", 36),
    ("sk_live_", "a Stripe key", 20),
];

/// What credential `text` seems to hold, if any.
pub(crate) fn find_secret(text: &str) -> Option<&'static str> {
    if text.contains("-----BEGIN") && text.contains("PRIVATE KEY") {
        return Some("a private key");
    }
    TOKENS
        .iter()
        .find_map(|(prefix, what, length)| {
            follows(text, prefix, |c| {
                c.is_ascii_alphanumeric() || matches!(c, '_' | '-')
            })
            .any(|run| run >= *length)
            .then_some(*what)
        })
        .or_else(|| {
            // A legacy OpenAI key: `sk-` and 48 letters and digits, nothing
            // else, so kebab-case names starting `sk-` are not taken for one.
            follows(text, "sk-", |c| c.is_ascii_alphanumeric())
                .any(|run| run >= LEGACY_OPENAI)
                .then_some("an OpenAI API key")
        })
}

/// Characters of a legacy OpenAI key after `sk-`.
const LEGACY_OPENAI: usize = 48;

/// For each `prefix` starting a word in `text`, how many characters
/// matching `token` follow it.
fn follows<'a>(
    text: &'a str,
    prefix: &'a str,
    token: impl Fn(char) -> bool + 'a,
) -> impl Iterator<Item = usize> + 'a {
    text.match_indices(prefix).filter_map(move |(at, _)| {
        let starts_word = text[..at]
            .chars()
            .next_back()
            .is_none_or(|c| !c.is_ascii_alphanumeric());
        starts_word.then(|| {
            text[at + prefix.len()..]
                .chars()
                .take_while(|&c| token(c))
                .count()
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secret_files_are_known_by_name() {
        for secret in [
            ".env",
            "app/.env.production",
            "deploy/server.pem",
            "home/.ssh/config",
            "home/.SSH/config",
            ".Aws/config",
            "id_rsa.pub",
            "id_ed25519",
            "config/credentials.json",
            "secrets.yaml",
            ".npmrc",
            "CERT.P12",
        ] {
            assert!(secret_path(Path::new(secret)).is_some(), "{secret}");
        }
        for fine in [
            "src/main.rs",
            ".env.example",
            "docs/keys.md",
            "crates/relay/src/token.rs",
            "README.md",
        ] {
            assert_eq!(secret_path(Path::new(fine)), None, "{fine}");
        }
    }

    #[test]
    fn known_token_shapes_are_found_and_lookalikes_are_not() {
        let aws = "key = AKIAIOSFODNN7EXAMPLE\n";
        assert_eq!(find_secret(aws), Some("an AWS access key"));
        let github = format!("token: ghp_{}", "a1".repeat(18));
        assert_eq!(find_secret(&github), Some("a GitHub token"));
        let anthropic = format!("ANTHROPIC_API_KEY=sk-ant-api03-{}", "x".repeat(40));
        assert_eq!(find_secret(&anthropic), Some("an Anthropic API key"));
        for openai in [
            format!("OPENAI_API_KEY=sk-{}", "Ab3".repeat(16)),
            format!("OPENAI_API_KEY=sk-svcacct-{}", "Ab3_".repeat(20)),
            format!("OPENAI_ADMIN_KEY=sk-admin-{}", "Ab3_".repeat(20)),
            format!("OPENAI_API_KEY=sk-proj-{}", "Ab3_".repeat(20)),
        ] {
            assert_eq!(find_secret(&openai), Some("an OpenAI API key"), "{openai}");
        }
        let key = "-----BEGIN OPENSSH PRIVATE KEY-----\nb3BlbnNzaC1rZXk=\n";
        assert_eq!(find_secret(key), Some("a private key"));
        for fine in [
            "fn ghp_parse() {}",
            "let task = TASKAKIAIOSFODNN7EXAMPLE;",
            "the token is stored hashed",
            "-----BEGIN PUBLIC KEY-----",
            "sk-ant- is the prefix",
            "the sk-learn-style-name-for-a-very-long-kebab-case-identifier-here",
            "sk-short",
        ] {
            assert_eq!(find_secret(fine), None, "{fine}");
        }
    }
}
