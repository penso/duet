//! What a handoff never carries: files that look like secrets by their
//! name, or by a key on any line of their patch.
//!
//! This is a backstop, not a guarantee: ignored files are never read at
//! all, and the person reviews the summary before anything is sent.

/// File names, or name prefixes and suffixes, that hold secrets.
const NAMES: [&str; 13] = [
    ".netrc",
    ".npmrc",
    ".pypirc",
    ".pgpass",
    ".git-credentials",
    ".dockercfg",
    "credentials",
    "credentials.json",
    "secrets.json",
    "secrets.yaml",
    "secrets.yml",
    "kubeconfig",
    "service-account.json",
];
const PREFIXES: [&str; 5] = [".env", "id_rsa", "id_ecdsa", "id_ed25519", "id_dsa"];
const SUFFIXES: [&str; 12] = [
    ".pem",
    ".key",
    ".p12",
    ".pfx",
    ".p8",
    ".der",
    ".keystore",
    ".jks",
    ".kdbx",
    ".gpg",
    ".asc",
    ".tfvars",
];
/// `.env` files that only describe what to set.
const EXAMPLES: [&str; 3] = [".example", ".sample", ".template"];

/// Key prefixes, as their issuers write them: GitHub, GitLab, Slack,
/// Anthropic, OpenAI, Stripe, Google.
const KEY_PREFIXES: [&str; 19] = [
    "ghp_",
    "gho_",
    "ghu_",
    "ghs_",
    "ghr_",
    "github_pat_",
    "glpat-",
    "xoxa-",
    "xoxb-",
    "xoxp-",
    "xoxr-",
    "xoxs-",
    "sk-ant-",
    "sk-proj-",
    "sk-svcacct-",
    "sk_live_",
    "rk_live_",
    "sk_test_",
    "AIza",
];

/// Words only secrets sit next to, in any case: `AWS_SECRET_ACCESS_KEY=`,
/// and every armored private key (`-----BEGIN RSA PRIVATE KEY-----`,
/// `-----BEGIN PGP PRIVATE KEY BLOCK-----`, ...).
const WORDS: [&str; 3] = [
    "aws_secret_access_key",
    "private key-----",
    "private key block",
];

/// Whether a path (as git writes it) names a file that holds secrets.
pub(crate) fn is_secret_path(path: &str) -> bool {
    let name = path
        .rsplit('/')
        .next()
        .unwrap_or(path)
        .trim_matches('"')
        .to_ascii_lowercase();
    if PREFIXES.iter().any(|prefix| name.starts_with(prefix)) {
        let example = EXAMPLES.iter().any(|example| name.ends_with(example));
        let public = name.ends_with(".pub");
        return !(example || public);
    }
    NAMES.contains(&name.as_str()) || SUFFIXES.iter().any(|suffix| name.ends_with(suffix))
}

/// Whether any line of a patch holds something that looks like a key:
/// added, removed (an unpushed key the host deleted since), or context.
pub(crate) fn holds_secret(patch: &str) -> bool {
    patch.lines().any(|line| {
        let lower = line.to_ascii_lowercase();
        KEY_PREFIXES.iter().any(|prefix| line.contains(prefix))
            || WORDS.iter().any(|word| lower.contains(word))
            || has_token(line, "AKIA", 16, |b| {
                b.is_ascii_uppercase() || b.is_ascii_digit()
            })
            || has_token(line, "npm_", 36, u8::is_ascii_alphanumeric)
    })
}

/// `prefix` then `len` bytes that are all `allowed`: an AWS access key id
/// (`AKIA` and 16 upper-case letters or digits), or an npm token, which
/// `$npm_package_version` and the like are not.
fn has_token(line: &str, prefix: &str, len: usize, allowed: fn(&u8) -> bool) -> bool {
    line.match_indices(prefix).any(|(at, _)| {
        line.as_bytes()
            .get(at + prefix.len()..at + prefix.len() + len)
            .is_some_and(|rest| rest.iter().all(allowed))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secret_files_are_known_by_name() {
        for path in [
            ".env",
            "app/.env.local",
            "deploy/server.pem",
            "certs/tls.key",
            "~/.ssh/id_ed25519",
            "config/credentials.json",
            ".npmrc",
            ".git-credentials",
            "k8s/kubeconfig",
            "AuthKey_ABC.p8",
            "\"we\\303\\251ird/.env\"",
        ] {
            assert!(is_secret_path(path), "{path}");
        }
        for path in [
            ".env.example",
            "src/main.rs",
            "id_ed25519.pub",
            "docs/keys.md",
            "Cargo.toml",
        ] {
            assert!(!is_secret_path(path), "{path}");
        }
    }

    #[test]
    fn keys_are_found_on_any_line() {
        assert!(holds_secret("+token = \"ghp_abcdef\"\n"));
        assert!(holds_secret("+-----BEGIN OPENSSH PRIVATE KEY-----\n"));
        assert!(holds_secret("+AWS_KEY=AKIAIOSFODNN7EXAMPLE\n"));
        assert!(holds_secret("-token = \"ghp_abcdef\"\n"));
        assert!(holds_secret(" context sk-ant-x\n"));
        assert!(!holds_secret("+let akia = AKIA_short;\n fn main() {}\n"));
        for line in [
            "+export AWS_SECRET_ACCESS_KEY=wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY\n",
            "+-----BEGIN PGP PRIVATE KEY BLOCK-----\n",
            "+-----BEGIN RSA PRIVATE KEY-----\n",
            "+OPENAI_API_KEY=sk-proj-abc123def456\n",
            "+STRIPE_KEY=sk_live_51abcdef\n",
            "+//registry.npmjs.org/:_authToken=npm_abcdefghijklmnopqrstuvwxyz0123456789\n",
            "+SLACK=xoxs-1-2\n",
        ] {
            assert!(holds_secret(line), "{line}");
        }
        assert!(!holds_secret("+-----BEGIN PUBLIC KEY-----\n"));
        assert!(!holds_secret(
            "+echo $npm_package_version $npm_config_cache\n"
        ));
    }
}
