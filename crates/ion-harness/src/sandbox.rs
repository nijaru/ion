//! Single launch seam for process-spawning tools: resolves the program and
//! args that bash and MCP stdio actually exec, applying the OS sandbox named
//! by [`Policy`] at launch. Policy types live in `ion-agent`; enforcement
//! lives here. A sandbox that is requested but unsupported or uninitializable
//! is a hard refusal — never a silent downgrade to unsandboxed.

use std::{
    ffi::{OsStr, OsString},
    path::Path,
};

use ion_agent::{HostPermissions, Policy, ToolError};

#[cfg(any(target_os = "linux", test))]
mod linux;
#[cfg(any(target_vendor = "apple", test))]
mod seatbelt;

/// Resolved program + args for one spawn, plus an optional pre-exec
/// restriction (Landlock/seccomp state) applied in the child before exec.
#[derive(Debug)]
pub(super) struct Launch {
    program: OsString,
    args: Vec<OsString>,
    #[cfg(target_os = "linux")]
    root: Option<linux::Roots>,
}

impl Launch {
    pub fn program(&self) -> &OsStr {
        &self.program
    }

    pub fn args(&self) -> &[OsString] {
        &self.args
    }

    pub(super) fn command(self) -> tokio::process::Command {
        use std::process::Stdio;

        let mut cmd = tokio::process::Command::new(self.program());
        cmd.args(self.args())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        #[cfg(unix)]
        detach(cmd.as_std_mut());
        #[cfg(target_os = "linux")]
        if let Some(root) = self.root {
            linux::apply(cmd.as_std_mut(), root);
        }
        cmd
    }
}

#[cfg(unix)]
#[allow(unsafe_code)]
fn detach(cmd: &mut std::process::Command) {
    use std::os::unix::process::CommandExt;

    // A separate process group alone still lets /dev/tty reads stop the
    // worker with SIGTTIN. setsid also makes the child's PID its group ID.
    // SAFETY: setsid is async-signal-safe; the hook captures no parent state.
    unsafe {
        cmd.pre_exec(|| nix::unistd::setsid().map(|_| ()).map_err(Into::into));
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
    launch_in(program, args, policy, cwd, None)
}

pub(super) fn launch_in(
    program: &OsStr,
    args: &[OsString],
    policy: &Policy,
    cwd: &Path,
    workspace: Option<&Path>,
) -> Result<Launch, ToolError> {
    #[cfg(any(target_os = "linux", target_vendor = "apple"))]
    let root = || {
        let root = grant_root(cwd)?;
        if workspace.is_some_and(|bound| !root.starts_with(bound)) {
            return Err(ToolError::Denied(
                "shell directory outside workspace".into(),
            ));
        }
        Ok(root)
    };
    #[cfg(not(any(target_os = "linux", target_vendor = "apple")))]
    let _ = (cwd, workspace);
    match policy.permissions {
        HostPermissions::Unsandboxed => Ok(Launch {
            program: program.to_os_string(),
            args: args.to_vec(),
            #[cfg(target_os = "linux")]
            root: None,
        }),
        #[cfg(target_vendor = "apple")]
        HostPermissions::Seatbelt => Ok(seatbelt::launch(program, args, &root()?)),
        #[cfg(not(target_vendor = "apple"))]
        HostPermissions::Seatbelt => Err(ToolError::Failed(
            "Seatbelt sandbox is requested but this platform has no Seatbelt".into(),
        )),
        #[cfg(target_os = "linux")]
        HostPermissions::LandlockSeccomp => linux::launch(program, args, &root()?),
        #[cfg(not(target_os = "linux"))]
        HostPermissions::LandlockSeccomp => Err(ToolError::Failed(
            "Linux Landlock/seccomp sandbox is requested but this platform is not Linux".into(),
        )),
    }
}

#[cfg(any(target_os = "linux", target_vendor = "apple", test))]
fn grant_root(cwd: &Path) -> Result<std::path::PathBuf, ToolError> {
    let root = cwd.canonicalize().map_err(|err| {
        ToolError::Failed(format!(
            "cannot resolve sandbox write root {}: {err}",
            cwd.display()
        ))
    })?;
    if root.parent().is_none() || !root.is_dir() || root.to_str().is_none() {
        return Err(ToolError::Denied(
            "sandbox requires a non-root UTF-8 workspace directory".into(),
        ));
    }
    Ok(root)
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
    fn an_unresolvable_root_is_a_hard_refusal() {
        let dir = tempfile::tempdir().unwrap();
        let err = grant_root(&dir.path().join("missing")).unwrap_err();
        assert!(matches!(err, ToolError::Failed(_)), "{err}");
    }

    #[cfg(not(target_vendor = "apple"))]
    #[test]
    fn seatbelt_is_hard_refused_where_unsupported() {
        let err = launch(
            OsStr::new("/bin/sh"),
            &[],
            &policy(HostPermissions::Seatbelt),
            Path::new("/"),
        )
        .unwrap_err();
        assert!(matches!(err, ToolError::Failed(_)), "{err}");
    }

    #[cfg(not(target_os = "linux"))]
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
