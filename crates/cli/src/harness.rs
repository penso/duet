//! Which agent harness started `tma mcp`, found from the process tree.
//!
//! Harnesses start MCP servers as children, sometimes through a shell or
//! a launcher such as `npx` or `mise`, so ancestors are checked closest
//! first, through shells and launchers only: any other program in between
//! (a test runner, an editor) means `tma mcp` was not started by the
//! harness, and none is found.

use std::path::Path;

/// Ancestors checked above `tma mcp`.
const MAX_DEPTH: usize = 4;

/// Programs a harness may start `tma mcp` through.
const LAUNCHERS: &[&str] = &[
    "sh", "bash", "zsh", "dash", "fish", "env", "node", "bun", "deno", "npx", "npm", "pnpm",
    "bunx", "mise", "uv", "uvx",
];

fn is_launcher(program: &str) -> bool {
    Path::new(program.trim().trim_start_matches('-'))
        .file_name()
        .is_some_and(|name| LAUNCHERS.contains(&name.to_string_lossy().as_ref()))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Harness {
    ClaudeCode,
    Codex,
    Opencode,
}

impl Harness {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::ClaudeCode => "Claude Code",
            Self::Codex => "Codex",
            Self::Opencode => "opencode",
        }
    }

    /// The harness a program name belongs to, such as `claude` or
    /// `opencode.exe`.
    fn from_program(program: &str) -> Option<Self> {
        let name = Path::new(program.trim())
            .file_name()?
            .to_string_lossy()
            .to_lowercase();
        let name = name.strip_suffix(".exe").unwrap_or(&name);
        match name {
            "claude" => Some(Self::ClaudeCode),
            "codex" => Some(Self::Codex),
            "opencode" => Some(Self::Opencode),
            _ => None,
        }
    }
}

/// A harness process that is an ancestor of this one.
#[derive(Clone, Debug)]
pub(crate) struct Found {
    pub(crate) harness: Harness,
    pub(crate) pid: u32,
    /// Its command line, split on spaces (good enough for flag checks).
    pub(crate) args: Vec<String>,
}

impl Found {
    /// A harness server, such as opencode 2's background service
    /// (`opencode serve --service`): it starts MCP servers for every
    /// client, with the environment of wherever it was started, so its
    /// terminal pane is not the person's.
    pub(crate) fn is_server(&self) -> bool {
        self.harness == Harness::Opencode && self.args.iter().any(|arg| arg == "serve")
    }
}

/// The harness running this process, if one is found.
pub(crate) fn detect() -> Option<Found> {
    let mut pid = std::os::unix::process::parent_id();
    for _ in 0..MAX_DEPTH {
        let process = Process::read(pid)?;
        let harness = Harness::from_program(&process.comm).or_else(|| {
            // Scripts run by an interpreter (`node …/claude`) show the
            // interpreter as their program.
            process
                .args
                .iter()
                .take(2)
                .find_map(|arg| Harness::from_program(arg))
        });
        if let Some(harness) = harness {
            return Some(Found {
                harness,
                pid,
                args: process.args,
            });
        }
        if process.ppid <= 1 || !is_launcher(&process.comm) {
            return None;
        }
        pid = process.ppid;
    }
    None
}

/// The name of the program that started `tma mcp`.
pub(crate) fn parent_name() -> Option<String> {
    let process = Process::read(std::os::unix::process::parent_id())?;
    let name = Path::new(&process.comm)
        .file_name()?
        .to_string_lossy()
        .into_owned();
    (!name.is_empty()).then_some(name)
}

struct Process {
    ppid: u32,
    comm: String,
    args: Vec<String>,
}

impl Process {
    fn read(pid: u32) -> Option<Self> {
        let pid = pid.to_string();
        let ps = |field: &str| {
            let output = std::process::Command::new("ps")
                .args(["-o", field, "-p", &pid])
                .output()
                .ok()?;
            output
                .status
                .success()
                .then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned())
        };
        Some(Self {
            ppid: ps("ppid=")?.parse().ok()?,
            comm: ps("comm=")?,
            args: ps("args=")?.split_whitespace().map(str::to_owned).collect(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn programs_name_their_harness() {
        let cases = [
            ("/Users/me/.local/bin/claude", Some(Harness::ClaudeCode)),
            ("codex", Some(Harness::Codex)),
            (
                "/x/node_modules/@opencode/cli/bin/opencode.exe",
                Some(Harness::Opencode),
            ),
            ("/bin/zsh", None),
            ("claude-helper", None),
        ];
        for (program, expected) in cases {
            assert_eq!(Harness::from_program(program), expected, "{program}");
        }
    }

    #[test]
    fn only_shells_and_launchers_are_walked_through() {
        for program in ["/bin/zsh", "-zsh", "node", "/opt/homebrew/bin/npx"] {
            assert!(is_launcher(program), "{program}");
        }
        for program in ["cargo", "e2e-1234abcd", "nvim", "tma"] {
            assert!(!is_launcher(program), "{program}");
        }
    }

    #[test]
    fn opencode_servers_are_not_the_persons_terminal() {
        let found = |harness, args: &[&str]| Found {
            harness,
            pid: 1,
            args: args.iter().map(|arg| (*arg).to_owned()).collect(),
        };
        assert!(
            found(
                Harness::Opencode,
                &["/x/opencode.exe", "serve", "--service"]
            )
            .is_server()
        );
        assert!(!found(Harness::Opencode, &["opencode", "/repo"]).is_server());
        assert!(!found(Harness::Codex, &["codex", "serve"]).is_server());
    }

    #[test]
    fn reads_this_process_tree() {
        assert!(Process::read(std::process::id()).is_some_and(|p| p.ppid > 0));
    }
}
