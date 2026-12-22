#[cfg(target_vendor = "apple")]
use super::Launch;
#[cfg(target_vendor = "apple")]
use std::ffi::{OsStr, OsString};
use std::path::Path;
#[cfg(target_vendor = "apple")]
const SANDBOX_EXEC: &str = "/usr/bin/sandbox-exec";

#[cfg(target_vendor = "apple")]
pub(super) fn launch(program: &OsStr, args: &[OsString], root: &Path) -> Launch {
    let mut wrapped = vec![
        OsString::from("-p"),
        OsString::from(profile(root, home().as_deref())),
    ];
    wrapped.push(program.to_os_string());
    wrapped.extend_from_slice(args);
    Launch {
        program: OsString::from(SANDBOX_EXEC),
        args: wrapped,
    }
}

#[cfg(target_vendor = "apple")]
fn home() -> Option<std::path::PathBuf> {
    std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(std::path::PathBuf::from)
}

/// Seatbelt profile: writes and network are locked down, and reads under
/// `$HOME` are denied except the granted root and the toolchain trees a
/// build actually needs (rustup/cargo/mise/Homebrew) — so credential files
/// and Ion session stores stay unreadable from a sandboxed shell. Rule
/// order matters twice over: Seatbelt is last-match-wins, so write allows
/// follow the write deny and read allows follow the home read deny.
fn profile(root: &Path, home: Option<&Path>) -> String {
    let mut out = format!(
        "(version 1)\n(allow default)\n(deny network*)\n(deny file-write*)\n(allow file-write-data (literal \"/dev/null\"))\n(allow file-write* (subpath {}))\n",
        quote(root)
    );
    if let Some(home) = home {
        out += &format!(
            "(deny file-read* (subpath {}))\n\
             (allow file-read* (subpath {}) (subpath {}) (subpath {}) (subpath {}) (subpath \"/opt/homebrew\") (subpath \"/private/tmp\") (subpath \"/var/tmp\"))\n",
            quote(home),
            quote(root),
            quote(&home.join(".rustup")),
            quote(&home.join(".cargo")),
            quote(&home.join(".local/share/mise")),
        );
    }
    out
}

fn quote(path: &Path) -> String {
    let mut out = String::from("\"");
    for ch in path.to_string_lossy().chars() {
        if ch == '"' || ch == '\\' {
            out.push('\\');
        }
        out.push(ch);
    }
    out.push('"');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profile_generation_is_deterministic_and_root_sensitive() {
        let home = Path::new("/Users/test");
        let a = profile(Path::new("/tmp/grant"), Some(home));
        assert_eq!(a, profile(Path::new("/tmp/grant"), Some(home)));
        assert_ne!(a, profile(Path::new("/tmp/other"), Some(home)));
        assert!(a.contains("(deny network*)"));
        assert!(a.contains("(deny file-write*)"));
        assert!(a.contains("(allow file-write* (subpath \"/tmp/grant\")"));
        // Home reads denied, then the granted root and toolchain trees
        // re-allowed after the deny (last-match-wins).
        let deny = a.find("(deny file-read*").unwrap();
        let allow = a.find("(allow file-read*").unwrap();
        assert!(deny < allow);
        assert!(a.contains("(subpath \"/Users/test/.cargo\")"));
    }

    #[cfg(target_vendor = "apple")]
    #[test]
    fn seatbelt_wraps_the_program_with_a_resolved_root() {
        let dir = tempfile::tempdir().unwrap();
        let policy = ion_agent::Policy {
            permissions: ion_agent::HostPermissions::Seatbelt,
            worktree: false,
        };
        let launch = super::super::launch(
            OsStr::new("/bin/bash"),
            &[OsString::from("-c")],
            &policy,
            dir.path(),
        )
        .unwrap();
        let root = dir.path().canonicalize().unwrap();
        assert_eq!(
            launch.args()[1],
            OsString::from(profile(&root, home().as_deref()))
        );
        assert_eq!(launch.program(), OsStr::new(SANDBOX_EXEC));
        assert_eq!(launch.args()[0], OsStr::new("-p"));
        assert_eq!(launch.args()[2], OsStr::new("/bin/bash"));
        assert_eq!(launch.args()[3], OsStr::new("-c"));
    }
}
