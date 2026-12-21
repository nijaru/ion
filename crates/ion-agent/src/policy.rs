//! Pure host-permission policy types. No OS code: enforcement lives at
//! process launch in `ion-harness`; these types only describe intent.

use std::fmt;

use sha2::{Digest, Sha256};

/// OS sandbox to apply at process launch. The default is honest: no sandbox.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Hash)]
pub enum HostPermissions {
    /// Tools run with full host permissions; tool filters are not a sandbox.
    #[default]
    Unsandboxed,
    /// macOS Seatbelt (opt-in, enforced at process launch).
    Seatbelt,
    /// Linux Landlock + seccomp (opt-in, enforced at process launch).
    LandlockSeccomp,
}

impl HostPermissions {
    fn discriminant(&self) -> u8 {
        match self {
            Self::Unsandboxed => 0,
            Self::Seatbelt => 1,
            Self::LandlockSeccomp => 2,
        }
    }
}

impl fmt::Display for HostPermissions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unsandboxed => write!(
                f,
                "unsandboxed host execution (tool filters are not a sandbox)"
            ),
            Self::Seatbelt => write!(f, "macOS Seatbelt sandbox, enforced at process launch"),
            Self::LandlockSeccomp => {
                write!(
                    f,
                    "Linux Landlock/seccomp sandbox, enforced at process launch"
                )
            }
        }
    }
}

/// Bundled execution policy carried by every [`crate::ToolContext`].
#[derive(Debug, Clone, PartialEq, Eq, Default, Hash)]
pub struct Policy {
    /// OS sandbox mode; defaults to unsandboxed.
    pub permissions: HostPermissions,
    /// Workspace provisioning mode, not a security boundary.
    pub worktree: bool,
}

impl Policy {
    /// Deterministic identity over the full policy surface, for journaling
    /// and tool descriptions. Same policy always yields the same hash.
    pub fn execution_identity(&self) -> [u8; 32] {
        let mut h = Sha256::new();
        h.update(b"ion-policy-v1");
        h.update([self.permissions.discriminant(), self.worktree as u8]);
        h.finalize().into()
    }
}

impl fmt::Display for Policy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.permissions)?;
        if self.worktree {
            write!(f, ", managed git worktree")?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_is_unsandboxed_and_honest() {
        let policy = Policy::default();
        assert_eq!(policy.permissions, HostPermissions::Unsandboxed);
        assert!(!policy.worktree);
        let text = policy.to_string();
        assert!(text.contains("unsandboxed"));
        assert!(text.contains("not a sandbox"));
    }

    #[test]
    fn identity_is_deterministic_and_distinguishes_policies() {
        let a = Policy::default();
        let b = Policy::default();
        assert_eq!(a.execution_identity(), b.execution_identity());

        let seatbelt = Policy {
            permissions: HostPermissions::Seatbelt,
            worktree: false,
        };
        let landlock = Policy {
            permissions: HostPermissions::LandlockSeccomp,
            worktree: false,
        };
        let worktree = Policy {
            permissions: HostPermissions::Unsandboxed,
            worktree: true,
        };
        assert_ne!(a.execution_identity(), seatbelt.execution_identity());
        assert_ne!(seatbelt.execution_identity(), landlock.execution_identity());
        assert_ne!(a.execution_identity(), worktree.execution_identity());
        assert_ne!(seatbelt.execution_identity(), landlock.execution_identity());
    }

    #[test]
    fn display_mentions_sandbox_only_when_chosen() {
        assert!(!Policy::default().to_string().contains("Seatbelt"));
        let policy = Policy {
            permissions: HostPermissions::LandlockSeccomp,
            worktree: true,
        };
        let text = policy.to_string();
        assert!(text.contains("Landlock"));
        assert!(text.contains("worktree"));
    }
}
