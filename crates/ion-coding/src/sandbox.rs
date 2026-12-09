//! Single launch seam for process-spawning tools: resolves the program and
//! args that bash and MCP stdio actually exec, applying the OS sandbox named
//! by [`Policy`] at launch. Policy types live in `ion-runtime`; enforcement
//! lives here. A sandbox that is requested but unsupported or uninitializable
//! is a hard refusal — never a silent downgrade to unsandboxed.

use std::{
    ffi::{OsStr, OsString},
    path::Path,
};

use ion_runtime::{HostPermissions, Policy, ToolError};

#[cfg(target_vendor = "apple")]
const SANDBOX_EXEC: &str = "/usr/bin/sandbox-exec";

/// Resolved program + args for one spawn.
#[derive(Debug)]
pub(super) struct Launch {
    program: OsString,
    args: Vec<OsString>,
}

impl Launch {
    pub fn program(&self) -> &OsStr {
        &self.program
    }

    pub fn args(&self) -> &[OsString] {
        &self.args
    }
}

/// Resolves `program` + `args` for launch under `policy`. `cwd` is the
/// granted write root for a sandboxed launch.
pub(super) fn launch(
    program: &OsStr,
    args: &[OsString],
    policy: &Policy,
    cwd: &Path,
) -> Result<Launch, ToolError> {
    match policy.permissions {
        HostPermissions::Unsandboxed => Ok(Launch {
            program: program.to_os_string(),
            args: args.to_vec(),
        }),
        HostPermissions::Seatbelt => seatbelt(program, args, cwd),
        HostPermissions::LandlockSeccomp => Err(ToolError::Failed(
            "Linux Landlock/seccomp sandbox is requested but not yet implemented".into(),
        )),
    }
}

#[cfg(target_vendor = "apple")]
fn seatbelt(program: &OsStr, args: &[OsString], cwd: &Path) -> Result<Launch, ToolError> {
    // Resolve once at launch: a root that cannot be resolved is a refusal,
    // not a reason to launch unsandboxed.
    let root = cwd.canonicalize().map_err(|err| {
        ToolError::Failed(format!(
            "cannot resolve sandbox write root {}: {err}",
            cwd.display()
        ))
    })?;
    let mut wrapped = vec![
        OsString::from("-p"),
        OsString::from(profile(&root, home().as_deref())),
    ];
    wrapped.push(program.to_os_string());
    wrapped.extend_from_slice(args);
    Ok(Launch {
        program: OsString::from(SANDBOX_EXEC),
        args: wrapped,
    })
}

#[cfg(not(target_vendor = "apple"))]
fn seatbelt(_: &OsStr, _: &[OsString], _: &Path) -> Result<Launch, ToolError> {
    Err(ToolError::Failed(
        "Seatbelt sandbox is requested but this platform has no Seatbelt".into(),
    ))
}

/// Seatbelt profile: writes and network are locked down, and reads under
/// `$HOME` are denied except the granted root and the toolchain trees a
/// build actually needs (rustup/cargo/mise/Homebrew) — so credential files
/// and Ion session stores stay unreadable from a sandboxed shell. Rule
/// order matters twice over: Seatbelt is last-match-wins, so write allows
/// follow the write deny and read allows follow the home read deny.
#[cfg(target_vendor = "apple")]
fn home() -> Option<std::path::PathBuf> {
    std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(std::path::PathBuf::from)
}

#[cfg(target_vendor = "apple")]
fn profile(root: &Path, home: Option<&Path>) -> String {
    let mut out = format!(
        "(version 1)\n(allow default)\n(deny network*)\n(deny file-write*)\n(allow file-write* (subpath {}) (subpath \"/private/tmp\"))\n",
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

#[cfg(target_vendor = "apple")]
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

    fn policy(permissions: HostPermissions) -> Policy {
        Policy {
            permissions,
            worktree: false,
        }
    }

    #[test]
    fn unsandboxed_passes_the_program_through_unchanged() {
        let launch = launch(
            OsStr::new("/bin/bash"),
            &[OsString::from("-c")],
            &policy(HostPermissions::Unsandboxed),
            Path::new("/"),
        )
        .unwrap();
        assert_eq!(launch.program(), OsStr::new("/bin/bash"));
        assert_eq!(launch.args(), [OsString::from("-c")].as_slice());
    }

    #[test]
    fn profile_generation_is_deterministic_and_root_sensitive() {
        #[cfg(target_vendor = "apple")]
        {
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
    }

    #[cfg(target_vendor = "apple")]
    #[test]
    fn seatbelt_wraps_the_program_with_a_resolved_root() {
        let dir = tempfile::tempdir().unwrap();
        let launch =
            seatbelt(OsStr::new("/bin/bash"), &[OsString::from("-c")], dir.path()).unwrap();
        assert_eq!(launch.program(), OsStr::new(SANDBOX_EXEC));
        assert_eq!(launch.args()[0], OsStr::new("-p"));
        assert_eq!(launch.args()[2], OsStr::new("/bin/bash"));
        assert_eq!(launch.args()[3], OsStr::new("-c"));
    }

    #[cfg(target_vendor = "apple")]
    #[test]
    fn an_unresolvable_root_is_a_hard_refusal() {
        let err = seatbelt(
            OsStr::new("/bin/bash"),
            &[],
            Path::new("/definitely/does/not/exist"),
        )
        .unwrap_err();
        assert!(matches!(err, ToolError::Failed(_)), "{err}");
    }

    #[cfg(not(target_vendor = "apple"))]
    #[test]
    fn seatbelt_is_hard_refused_where_unsupported() {
        let err = seatbelt(OsStr::new("/bin/sh"), &[], Path::new("/")).unwrap_err();
        assert!(matches!(err, ToolError::Failed(_)), "{err}");
    }

    #[test]
    fn unimplemented_sandboxes_hard_refuse_instead_of_downgrading() {
        let err = launch(
            OsStr::new("/bin/sh"),
            &[],
            &policy(HostPermissions::LandlockSeccomp),
            Path::new("/"),
        )
        .unwrap_err();
        assert!(matches!(err, ToolError::Failed(_)), "{err}");
    }
}
