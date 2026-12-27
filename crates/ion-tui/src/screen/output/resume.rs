//! Program Resume (OSC 7577). Only the host knows what is safe to restart.
use std::{
    io::{self, Write},
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use base64::{Engine, engine::general_purpose::STANDARD};
use sha2::{Digest, Sha256};

use super::{ShadowDiff, WriteStatus};

const LIMIT: usize = 2048;

pub struct ResumeCommand {
    pub argv: Vec<String>,
    pub cwd: Option<PathBuf>,
}

impl ResumeCommand {
    fn encode(self) -> Option<String> {
        let program = self.argv.first()?;
        if self.argv.len() > 64
            || program.is_empty()
            || (!Path::new(program).is_absolute()
                && (program.starts_with('-') || program.contains(['/', '\\', ':'])))
        {
            return None;
        }
        let mut fields = String::from("argv=");
        for (index, arg) in self.argv.iter().enumerate() {
            if index != 0 {
                fields.push(',');
            }
            encode(&mut fields, arg)?;
        }
        if let Some(cwd) = self.cwd {
            if !cwd.is_absolute() {
                return None;
            }
            fields.push_str(":cwd=");
            encode(&mut fields, cwd.to_str()?)?;
        }
        Some(fields)
    }
}

fn encode(fields: &mut String, text: &str) -> Option<()> {
    if text.len() > LIMIT.saturating_sub(fields.len()) || text.chars().any(char::is_control) {
        return None;
    }
    STANDARD.encode_string(text, fields);
    Some(())
}

/// One terminal record across session changes. Never clear on drop: losing
/// the terminal is exactly when the record will be needed.
pub struct ProgramResume {
    token: String,
    command: Option<String>,
    dirty: bool,
}

impl ProgramResume {
    pub fn new(token: String) -> Option<Self> {
        if !(22..=64).contains(&token.len())
            || !token
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
        {
            return None;
        }
        Some(Self {
            token,
            command: None,
            dirty: false,
        })
    }

    /// A command that can't be represented must retire the preceding record.
    pub fn set(&mut self, command: Option<ResumeCommand>) {
        let command = command.and_then(ResumeCommand::encode);
        if self.command != command {
            self.command = command;
            self.dirty = true;
        }
    }

    pub fn report_again(&mut self) {
        self.dirty |= self.command.is_some();
    }

    /// Queue between frames, signing at publication rather than session selection.
    pub fn flush<W: Write>(&mut self, out: &mut ShadowDiff<W>) -> io::Result<WriteStatus> {
        if !self.dirty {
            return Ok(WriteStatus::Drained);
        }
        let time = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        if time == 0 {
            return Ok(WriteStatus::Drained);
        }
        let sequence = self.sequence(std::process::id(), time);
        let status = out.osc(sequence.into_bytes())?;
        self.dirty = false;
        Ok(status)
    }

    fn sequence(&mut self, pid: u32, time: u64) -> String {
        let sign = |fields: &str| {
            let body = format!("pid={pid}:time={time}:{fields}");
            // OSC 7577 specifies SHA-256(body || ':' || token), not HMAC.
            let mac = Sha256::new()
                .chain_update(&body)
                .chain_update(b":")
                .chain_update(&self.token)
                .finalize();
            format!("\x1b]7577;{body}:mac={mac:x}\x1b\\")
        };
        if let Some(fields) = &self.command {
            let sequence = sign(fields);
            if sequence.len() <= LIMIT {
                return sequence;
            }
            // Retire the oversized command too: a later handback or quit
            // must not issue another clear for it.
            self.command = None;
        }
        sign("clear=1")
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    const TOKEN: &str = "dummy-token-replace-me";

    fn command(args: &[&str]) -> ResumeCommand {
        ResumeCommand {
            argv: args.iter().map(|s| s.to_string()).collect(),
            cwd: None,
        }
    }

    #[test]
    fn protocol_vectors() {
        let mut resume = ProgramResume::new(TOKEN.into()).unwrap();
        resume.set(Some(command(&["resume-wrap", "ssh", "devbox"])));
        assert_eq!(
            resume.sequence(90412, 1795543200),
            "\x1b]7577;pid=90412:time=1795543200:argv=cmVzdW1lLXdyYXA=,c3No,ZGV2Ym94:mac=e76149d0ba54a83570ffab0583867dacdfa23928ba9d18604f0badea88b62b65\x1b\\"
        );
        #[cfg(unix)]
        {
            let mut cmd = command(&["lazygit"]);
            cmd.cwd = Some("/home/user/src/project".into());
            resume.set(Some(cmd));
            assert_eq!(
                resume.sequence(74877, 1795543200),
                "\x1b]7577;pid=74877:time=1795543200:argv=bGF6eWdpdA==:cwd=L2hvbWUvdXNlci9zcmMvcHJvamVjdA==:mac=35cb909805c380336efd3689a125acc774a9dec8422a1d21492ebec06ca758e1\x1b\\"
            );
        }
        resume.set(None);
        assert_eq!(
            resume.sequence(74877, 1795543200),
            "\x1b]7577;pid=74877:time=1795543200:clear=1:mac=c30603369f98fef581a4098be889175b0c74f0641e49f8b25f4326cb38f97c93\x1b\\"
        );
    }

    #[test]
    fn rejects_invalid_input() {
        for token in ["x".repeat(21), "x".repeat(65), format!("{TOKEN}:")] {
            assert!(ProgramResume::new(token).is_none());
        }
        for args in [
            vec![],
            vec![""],
            vec!["./ion"],
            vec!["-ion"],
            vec!["ion", "\n"],
            vec!["ion", "\u{9b}"],
            vec!["a"; 65],
        ] {
            assert!(command(&args).encode().is_none());
        }
        let mut cmd = command(&["ion"]);
        cmd.cwd = Some("relative".into());
        assert!(cmd.encode().is_none());
        assert_eq!(command(&["ion", ""]).encode().unwrap(), "argv=aW9u,");
    }

    #[test]
    fn replaces_repeats_and_clears_without_spamming() {
        let mut resume = ProgramResume::new(TOKEN.into()).unwrap();
        let mut out = ShadowDiff::new(Vec::new());
        resume.flush(&mut out).unwrap();
        for arg in ["a", "a", "b"] {
            resume.set(Some(command(&["ion", arg])));
            resume.flush(&mut out).unwrap();
        }
        resume.report_again();
        resume.flush(&mut out).unwrap();
        resume.set(Some(command(&["ion", &"x".repeat(1500)])));
        resume.flush(&mut out).unwrap();
        resume.report_again();
        resume.flush(&mut out).unwrap();
        resume.set(None);
        resume.flush(&mut out).unwrap();
        let bytes = String::from_utf8(out.into_inner()).unwrap();
        assert_eq!(bytes.matches(":argv=").count(), 3);
        assert_eq!(bytes.matches(":clear=1").count(), 1);
        assert!(!bytes.contains(TOKEN));
    }
}
