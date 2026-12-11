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

/// Resolved program + args for one spawn, plus an optional pre-exec
/// restriction (Landlock/seccomp state) applied in the child before exec.
#[derive(Debug)]
pub(super) struct Launch {
    program: OsString,
    args: Vec<OsString>,
    // Read only by the Linux pre-exec path.
    #[allow(dead_code)]
    pre: Option<PreExec>,
}

/// Canonicalized grant root for a Linux sandboxed launch.
#[cfg(target_os = "linux")]
#[derive(Debug)]
struct PreExec {
    root: std::path::PathBuf,
}

#[cfg(not(target_os = "linux"))]
#[derive(Debug)]
struct PreExec;

impl Launch {
    pub fn program(&self) -> &OsStr {
        &self.program
    }

    pub fn args(&self) -> &[OsString] {
        &self.args
    }

    /// Installs the launch restriction in the child at spawn (unix only;
    /// a no-op for unsandboxed launches).
    #[cfg(all(unix, target_os = "linux"))]
    #[allow(unsafe_code)]
    pub(super) fn apply(&self, cmd: &mut std::process::Command) {
        use std::os::unix::process::CommandExt;
        if let Some(pre) = &self.pre {
            let root = pre.root.clone();
            // SAFETY: the closure only runs syscalls and reads its owned
            // root path; it touches no parent-process state.
            unsafe {
                cmd.pre_exec(move || restrict(&root));
            }
        }
    }

    #[cfg(all(unix, not(target_os = "linux")))]
    pub(super) fn apply(&self, _cmd: &mut std::process::Command) {}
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
            pre: None,
        }),
        HostPermissions::Seatbelt => seatbelt(program, args, cwd),
        HostPermissions::LandlockSeccomp => landlock_launch(program, args, cwd),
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
        pre: None,
    })
}

#[cfg(not(target_vendor = "apple"))]
fn seatbelt(_: &OsStr, _: &[OsString], _: &Path) -> Result<Launch, ToolError> {
    Err(ToolError::Failed(
        "Seatbelt sandbox is requested but this platform has no Seatbelt".into(),
    ))
}

#[cfg(target_os = "linux")]
fn landlock_launch(program: &OsStr, args: &[OsString], cwd: &Path) -> Result<Launch, ToolError> {
    // Resolve once at launch: a root that cannot be resolved is a refusal,
    // not a reason to launch unsandboxed.
    let root = cwd.canonicalize().map_err(|err| {
        ToolError::Failed(format!(
            "cannot resolve sandbox write root {}: {err}",
            cwd.display()
        ))
    })?;
    Ok(Launch {
        program: program.to_os_string(),
        args: args.to_vec(),
        pre: Some(PreExec { root }),
    })
}

#[cfg(not(target_os = "linux"))]
fn landlock_launch(_: &OsStr, _: &[OsString], _: &Path) -> Result<Launch, ToolError> {
    Err(ToolError::Failed(
        "Linux Landlock/seccomp sandbox is requested but this platform is not Linux".into(),
    ))
}

// Landlock access-right bits (uapi <linux/landlock.h>), in ABI order.
#[cfg(any(target_os = "linux", test))]
const FS_EXECUTE: u64 = 1 << 0;
#[cfg(any(target_os = "linux", test))]
const FS_WRITE_FILE: u64 = 1 << 1;
#[cfg(any(target_os = "linux", test))]
const FS_READ_FILE: u64 = 1 << 2;
#[cfg(any(target_os = "linux", test))]
const FS_READ_DIR: u64 = 1 << 3;
#[cfg(any(target_os = "linux", test))]
const FS_REMOVE_DIR: u64 = 1 << 4;
#[cfg(any(target_os = "linux", test))]
const FS_REMOVE_FILE: u64 = 1 << 5;
#[cfg(any(target_os = "linux", test))]
const FS_MAKE_CHAR: u64 = 1 << 6;
#[cfg(any(target_os = "linux", test))]
const FS_MAKE_DIR: u64 = 1 << 7;
#[cfg(any(target_os = "linux", test))]
const FS_MAKE_REG: u64 = 1 << 8;
#[cfg(any(target_os = "linux", test))]
const FS_MAKE_SOCK: u64 = 1 << 9;
#[cfg(any(target_os = "linux", test))]
const FS_MAKE_FIFO: u64 = 1 << 10;
#[cfg(any(target_os = "linux", test))]
const FS_MAKE_BLOCK: u64 = 1 << 11;
#[cfg(any(target_os = "linux", test))]
const FS_MAKE_SYM: u64 = 1 << 12;
#[cfg(any(target_os = "linux", test))]
const FS_REFER: u64 = 1 << 13;
#[cfg(any(target_os = "linux", test))]
const FS_TRUNCATE: u64 = 1 << 14;
#[cfg(any(target_os = "linux", test))]
const FS_IOCTL_DEV: u64 = 1 << 15;
#[cfg(target_os = "linux")]
const NET_TCP_BIND: u64 = 1 << 0;
#[cfg(target_os = "linux")]
const NET_TCP_CONNECT: u64 = 1 << 1;

/// Filesystem rights handled for a Landlock ABI version: everything the
/// kernel at that ABI defines, so the ruleset denies by default outside
/// the granted roots.
#[cfg(any(target_os = "linux", test))]
fn fs_mask(abi: i32) -> u64 {
    let mut mask = FS_EXECUTE
        | FS_WRITE_FILE
        | FS_READ_FILE
        | FS_READ_DIR
        | FS_REMOVE_DIR
        | FS_REMOVE_FILE
        | FS_MAKE_CHAR
        | FS_MAKE_DIR
        | FS_MAKE_REG
        | FS_MAKE_SOCK
        | FS_MAKE_FIFO
        | FS_MAKE_BLOCK
        | FS_MAKE_SYM;
    if abi >= 2 {
        mask |= FS_REFER | FS_TRUNCATE;
    }
    if abi >= 3 {
        mask |= FS_IOCTL_DEV;
    }
    mask
}

/// Read+execute rights for system trees (binaries, libraries, config).
#[cfg(any(target_os = "linux", test))]
fn fs_read_exec(_abi: i32) -> u64 {
    FS_READ_FILE | FS_READ_DIR | FS_EXECUTE
}

/// One classic-BPF instruction (`struct sock_filter` layout).
#[cfg(any(target_os = "linux", test))]
#[derive(Debug, PartialEq, Eq)]
#[repr(C)]
struct Ins {
    code: u16,
    jt: u8,
    jf: u8,
    k: u32,
}

#[cfg(any(target_os = "linux", test))]
const BPF_LD_ABS_W: u16 = 0x20; // BPF_LD|BPF_W|BPF_ABS
#[cfg(any(target_os = "linux", test))]
const BPF_JEQ_K: u16 = 0x15; // BPF_JMP|BPF_JEQ|BPF_K
#[cfg(any(target_os = "linux", test))]
const BPF_RET_K: u16 = 0x16; // BPF_RET|BPF_K
#[cfg(any(target_os = "linux", test))]
const RET_ALLOW: u32 = 0x7fff_0000; // SECCOMP_RET_ALLOW
#[cfg(any(target_os = "linux", test))]
const RET_ERRNO_EPERM: u32 = 0x0005_0001; // SECCOMP_RET_ERRNO | EPERM

/// Seccomp filter denying the listed syscalls with EPERM and allowing
/// everything else. The syscall-number offset in `seccomp_data` is 0.
#[cfg(any(target_os = "linux", test))]
fn deny_filter(denied: &[i32]) -> Vec<Ins> {
    let mut out = vec![Ins {
        code: BPF_LD_ABS_W,
        jt: 0,
        jf: 0,
        k: 0,
    }];
    let last = out.len() + denied.len() + 1;
    for (i, nr) in denied.iter().enumerate() {
        out.push(Ins {
            code: BPF_JEQ_K,
            jt: (last - (1 + i) - 1) as u8,
            jf: 0,
            k: *nr as u32,
        });
    }
    out.push(Ins {
        code: BPF_RET_K,
        jt: 0,
        jf: 0,
        k: RET_ALLOW,
    });
    out.push(Ins {
        code: BPF_RET_K,
        jt: 0,
        jf: 0,
        k: RET_ERRNO_EPERM,
    });
    out
}

#[cfg(target_os = "linux")]
#[allow(unsafe_code)]
fn restrict(root: &Path) -> std::io::Result<()> {
    // NO_NEW_PRIVS is required before installing a seccomp filter.
    if unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    landlock(root)?;
    seccomp_deny_network()
}

#[cfg(target_os = "linux")]
#[allow(unsafe_code)]
fn landlock(root: &Path) -> std::io::Result<()> {
    let abi = unsafe {
        libc::syscall(
            libc::SYS_landlock_create_ruleset,
            std::ptr::null::<libc::c_void>(),
            0usize,
            1u32, // LANDLOCK_CREATE_RULESET_VERSION
        )
    };
    if abi < 0 {
        return Err(std::io::Error::last_os_error());
    }
    let abi = abi as i32;
    #[repr(C)]
    struct RulesetAttr {
        handled_access_fs: u64,
        handled_access_net: u64,
    }
    let handled_net = if abi >= 4 {
        NET_TCP_BIND | NET_TCP_CONNECT
    } else {
        0
    };
    let attr = RulesetAttr {
        handled_access_fs: fs_mask(abi),
        handled_access_net: handled_net,
    };
    // The net field exists only from ABI 4; older kernels reject the
    // larger struct.
    let size = if abi >= 4 {
        std::mem::size_of::<RulesetAttr>()
    } else {
        std::mem::size_of::<u64>()
    };
    let fd = unsafe {
        libc::syscall(
            libc::SYS_landlock_create_ruleset,
            &attr as *const RulesetAttr,
            size,
            0u32,
        )
    };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    let fd = fd as libc::c_int;
    let result = (|| {
        add_beneath(fd, Path::new("/"), fs_read_exec(abi))?;
        add_beneath(fd, root, fs_mask(abi))?;
        let tmp = Path::new("/tmp");
        if tmp.exists() {
            add_beneath(fd, tmp, fs_mask(abi))?;
        }
        if unsafe { libc::syscall(libc::SYS_landlock_restrict_self, fd, 0u32) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(())
    })();
    unsafe { libc::close(fd) };
    result
}

#[cfg(target_os = "linux")]
#[allow(unsafe_code)]
fn add_beneath(ruleset: libc::c_int, path: &Path, allowed: u64) -> std::io::Result<()> {
    use std::ffi::CString;
    let cpath = CString::new(path.as_os_str().as_encoded_bytes())
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "path has NUL"))?;
    let parent = unsafe { libc::open(cpath.as_ptr(), libc::O_PATH | libc::O_CLOEXEC) };
    if parent < 0 {
        return Err(std::io::Error::last_os_error());
    }
    #[repr(C)]
    struct PathBeneath {
        allowed_access_fs: u64,
        parent_fd: i32,
    }
    let attr = PathBeneath {
        allowed_access_fs: allowed,
        parent_fd: parent,
    };
    // LANDLOCK_RULE_PATH_BENEATH = 0.
    let rc = unsafe {
        libc::syscall(
            libc::SYS_landlock_add_rule,
            ruleset,
            0u32,
            &attr as *const PathBeneath,
            0u32,
        )
    };
    let err = if rc != 0 {
        Some(std::io::Error::last_os_error())
    } else {
        None
    };
    unsafe { libc::close(parent) };
    match err {
        Some(err) => Err(err),
        None => Ok(()),
    }
}

#[cfg(target_os = "linux")]
#[allow(unsafe_code)]
fn seccomp_deny_network() -> std::io::Result<()> {
    // Refuse network syscalls outright (any family): staying off the
    // network is the policy, and seccomp cannot dereference sockaddr
    // pointers to distinguish AF_UNIX safely. Tools that need unix
    // sockets must run unsandboxed.
    let denied = [
        libc::SYS_socket as i32,
        libc::SYS_connect as i32,
        libc::SYS_bind as i32,
        libc::SYS_listen as i32,
        libc::SYS_accept4 as i32,
    ];
    let filter = deny_filter(&denied);
    #[repr(C)]
    struct Fprog {
        len: u16,
        filter: *const Ins,
    }
    let prog = Fprog {
        len: filter.len() as u16,
        filter: filter.as_ptr(),
    };
    if unsafe { libc::prctl(libc::PR_SET_SECCOMP, libc::SECCOMP_MODE_FILTER, &prog) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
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
    fn fs_masks_grow_with_abi_and_stay_within_defined_bits() {
        let defined = (1 << 16) - 1;
        let mut prev = 0;
        for abi in 1..=6 {
            let mask = fs_mask(abi);
            assert_eq!(mask & !defined, 0, "abi {abi}");
            assert!(mask & prev == prev, "abi {abi} must extend {prev:#x}");
            prev = mask;
            let exec = fs_read_exec(abi);
            assert_eq!(exec & !mask, 0, "abi {abi}");
            assert!(exec & FS_READ_FILE != 0 && exec & FS_READ_DIR != 0);
        }
        assert_ne!(fs_mask(1) & FS_EXECUTE, 0);
        assert_eq!(fs_mask(1) & FS_REFER, 0);
        assert_ne!(fs_mask(2) & FS_REFER, 0);
        assert_ne!(fs_mask(3) & FS_IOCTL_DEV, 0);
    }

    #[test]
    fn deny_filter_targets_every_listed_syscall() {
        let denied = [41, 42];
        let filter = deny_filter(&denied);
        assert_eq!(filter.len(), denied.len() + 3);
        assert_eq!(filter[0].code, BPF_LD_ABS_W);
        assert_eq!(filter[0].k, 0);
        for (i, nr) in denied.iter().enumerate() {
            let ins = &filter[1 + i];
            assert_eq!(ins.code, BPF_JEQ_K);
            assert_eq!(ins.k, *nr as u32);
            // True branch lands exactly on the ERRNO return.
            assert_eq!(1 + i + 1 + ins.jt as usize, filter.len() - 1);
        }
        assert_eq!(filter[filter.len() - 2].k, RET_ALLOW);
        assert_eq!(filter[filter.len() - 1].code, BPF_RET_K);
        assert_eq!(filter[filter.len() - 1].k, RET_ERRNO_EPERM);
        assert_eq!(deny_filter(&[]).len(), 3);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn landlock_launch_resolves_the_grant_root() {
        let dir = tempfile::tempdir().unwrap();
        let launch = launch(
            OsStr::new("/bin/sh"),
            &[],
            &policy(HostPermissions::LandlockSeccomp),
            dir.path(),
        )
        .unwrap();
        assert_eq!(launch.program(), OsStr::new("/bin/sh"));
        assert!(launch.pre.is_some());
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
