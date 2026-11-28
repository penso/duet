//! What a handoff never carries: files that look like secrets by their
//! name, or by what their changes add.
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

/// Text that only secrets contain.
const MARKERS: [&str; 10] = [
    "PRIVATE KEY-----",
    "aws_secret_access_key",
    "ghp_",
    "gho_",
    "github_pat_",
    "glpat-",
    "xoxb-",
    "xoxp-",
    "sk-ant-",
    "AIza",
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

/// Whether the lines a patch adds hold something that looks like a key.
pub(crate) fn adds_secret(patch: &str) -> bool {
    patch
        .lines()
        .filter(|line| line.starts_with('+') && !line.starts_with("+++"))
        .any(|line| MARKERS.iter().any(|marker| line.contains(marker)) || has_aws_key(line))
}

/// `AKIA` then 16 upper-case letters or digits: an AWS access key id.
fn has_aws_key(line: &str) -> bool {
    line.match_indices("AKIA").any(|(at, _)| {
        let rest = &line.as_bytes()[at + 4..];
        rest.len() >= 16
            && rest[..16]
                .iter()
                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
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
    fn added_keys_are_found_removed_ones_are_not() {
        assert!(adds_secret("+token = \"ghp_abcdef\"\n"));
        assert!(adds_secret("+-----BEGIN OPENSSH PRIVATE KEY-----\n"));
        assert!(adds_secret("+AWS_KEY=AKIAIOSFODNN7EXAMPLE\n"));
        assert!(!adds_secret("-token = \"ghp_abcdef\"\n context ghp_x\n"));
        assert!(!adds_secret("+let akia = AKIA_short;\n"));
    }
}
