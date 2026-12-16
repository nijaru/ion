#[cfg(target_os = "linux")]
use super::Launch;
#[cfg(target_os = "linux")]
use std::{
    ffi::{OsStr, OsString},
    fs::File,
    os::fd::AsRawFd,
    path::Path,
};

#[cfg(target_os = "linux")]
#[derive(Debug)]
pub(super) struct Roots {
    host: File,
    workspace: File,
}

#[cfg(target_os = "linux")]
pub(super) fn launch(
    program: &OsStr,
    args: &[OsString],
    root: &Path,
) -> Result<Launch, ion_agent::ToolError> {
    use std::os::unix::fs::OpenOptionsExt;
    let workspace = File::options()
        .read(true)
        .custom_flags(libc::O_PATH | libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(root)?;
    Ok(Launch {
        program: program.to_os_string(),
        args: args.to_vec(),
        root: Some(Roots {
            host: File::open("/")?,
            workspace,
        }),
    })
}

#[cfg(target_os = "linux")]
#[allow(unsafe_code)]
pub(super) fn apply(cmd: &mut std::process::Command, root: Roots) {
    use std::os::unix::process::CommandExt;
    // A forked child cannot safely allocate or acquire locks held by other threads.
    let filter = network_filter();
    // SAFETY: only syscalls and stack values in the hook; the closure owns
    // both close-on-exec descriptors and the immutable filter backing store.
    unsafe {
        cmd.pre_exec(move || restrict(&root, &filter));
    }
}

// Landlock access-right bits (uapi <linux/landlock.h>), in ABI order.
const FS_EXECUTE: u64 = 1 << 0;
const FS_WRITE_FILE: u64 = 1 << 1;
const FS_READ_FILE: u64 = 1 << 2;
const FS_READ_DIR: u64 = 1 << 3;
const FS_REMOVE_DIR: u64 = 1 << 4;
const FS_REMOVE_FILE: u64 = 1 << 5;
const FS_MAKE_CHAR: u64 = 1 << 6;
const FS_MAKE_DIR: u64 = 1 << 7;
const FS_MAKE_REG: u64 = 1 << 8;
const FS_MAKE_SOCK: u64 = 1 << 9;
const FS_MAKE_FIFO: u64 = 1 << 10;
const FS_MAKE_BLOCK: u64 = 1 << 11;
const FS_MAKE_SYM: u64 = 1 << 12;
const FS_REFER: u64 = 1 << 13;
const FS_TRUNCATE: u64 = 1 << 14;
const FS_IOCTL_DEV: u64 = 1 << 15;
#[cfg(target_os = "linux")]
const NET_TCP_BIND: u64 = 1 << 0;
#[cfg(target_os = "linux")]
const NET_TCP_CONNECT: u64 = 1 << 1;

/// Filesystem rights handled for a Landlock ABI version: everything the
/// kernel at that ABI defines, so the ruleset denies by default outside
/// the granted roots.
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
fn fs_read_exec(_abi: i32) -> u64 {
    FS_READ_FILE | FS_READ_DIR | FS_EXECUTE
}

/// One classic-BPF instruction (`struct sock_filter` layout).
#[derive(Debug, PartialEq, Eq)]
#[repr(C)]
struct Ins {
    code: u16,
    jt: u8,
    jf: u8,
    k: u32,
}

const BPF_LD_ABS_W: u16 = 0x20; // BPF_LD|BPF_W|BPF_ABS
const BPF_JEQ_K: u16 = 0x15; // BPF_JMP|BPF_JEQ|BPF_K
const BPF_RET_K: u16 = 0x06; // BPF_RET|BPF_K
const RET_ALLOW: u32 = 0x7fff_0000; // SECCOMP_RET_ALLOW
const RET_ERRNO_EPERM: u32 = 0x0005_0001; // SECCOMP_RET_ERRNO | EPERM

/// Seccomp filter denying the listed syscalls with EPERM and allowing
/// everything else. The syscall-number offset in `seccomp_data` is 0.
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
fn restrict(root: &Roots, filter: &[Ins]) -> std::io::Result<()> {
    // NO_NEW_PRIVS is required before installing a seccomp filter.
    if unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    landlock(root)?;
    seccomp_deny_network(filter)
}

#[cfg(target_os = "linux")]
#[allow(unsafe_code)]
fn landlock(root: &Roots) -> std::io::Result<()> {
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
    // Earlier ABIs cannot mediate file truncation. Do not advertise a
    // workspace write boundary when the kernel cannot enforce it.
    if abi < 3 {
        return Err(std::io::Error::from_raw_os_error(libc::EOPNOTSUPP));
    }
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
        add_beneath(fd, &root.host, fs_read_exec(abi))?;
        add_beneath(fd, &root.workspace, fs_mask(abi))?;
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
fn add_beneath(ruleset: libc::c_int, parent: &File, allowed: u64) -> std::io::Result<()> {
    #[repr(C)]
    struct PathBeneath {
        allowed_access_fs: u64,
        parent_fd: i32,
    }
    let attr = PathBeneath {
        allowed_access_fs: allowed,
        parent_fd: parent.as_raw_fd(),
    };
    // LANDLOCK_RULE_PATH_BENEATH = 1.
    let rc = unsafe {
        libc::syscall(
            libc::SYS_landlock_add_rule,
            ruleset,
            1u32,
            &attr as *const PathBeneath,
            0u32,
        )
    };
    if rc != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn network_filter() -> Vec<Ins> {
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
    deny_filter(&denied)
}

#[cfg(target_os = "linux")]
#[allow(unsafe_code)]
fn seccomp_deny_network(filter: &[Ins]) -> std::io::Result<()> {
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

#[cfg(test)]
mod tests {
    use super::*;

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
        let root = dir.path().canonicalize().unwrap();
        let policy = ion_agent::Policy {
            permissions: ion_agent::HostPermissions::LandlockSeccomp,
            worktree: false,
        };
        let launch = super::super::launch(OsStr::new("/bin/sh"), &[], &policy, dir.path()).unwrap();
        assert_eq!(launch.program(), OsStr::new("/bin/sh"));
        let fd = launch.root.unwrap().workspace;
        assert_eq!(
            std::fs::read_link(format!("/proc/self/fd/{}", fd.as_raw_fd())).unwrap(),
            root
        );
    }
}
