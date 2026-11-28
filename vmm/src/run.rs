//! What a run asks the guest init to run: a command, its environment and
//! working directory (the guest side is kernel patch 0009 and the init's
//! command.rs). It belongs to the run: a snapshot carries it.

use anyhow::{Result, bail};

use crate::codec::{Dec, Enc};
use crate::report::Json;

/// The environment a command starts with; `--env` replaces or adds to it.
pub const DEFAULT_ENV: [(&str, &str); 3] =
    [("PATH", "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin"), ("HOME", "/root"), ("LANG", "C.UTF-8")];

/// The largest description the guest can read: 4096 pages.
const MAX_DESCRIPTION: usize = 4096 * 4096;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Command {
    pub argv: Vec<String>,
    /// `KEY=VALUE`, the defaults first.
    pub env: Vec<String>,
    pub workdir: String,
}

impl Command {
    /// Checks what the command line gave. `env` holds `KEY=VALUE` entries,
    /// each replacing the default of the same key or added after them.
    pub fn new(argv: Vec<String>, env: &[String], workdir: String) -> Result<Self> {
        if argv.is_empty() {
            bail!("the command is empty");
        }
        if let Some(s) = argv.iter().chain(env).chain([&workdir]).find(|s| s.contains('\0')) {
            bail!("{s:?} contains a NUL byte");
        }
        if !workdir.starts_with('/') {
            bail!("--workdir {workdir:?} is not an absolute path");
        }
        let mut merged: Vec<(String, String)> =
            DEFAULT_ENV.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        for entry in env {
            let Some((key, value)) = entry.split_once('=').filter(|(k, _)| !k.is_empty()) else {
                bail!("--env {entry:?} is not KEY=VALUE");
            };
            match merged.iter_mut().find(|(k, _)| k == key) {
                Some(existing) => existing.1 = value.to_string(),
                None => merged.push((key.to_string(), value.to_string())),
            }
        }
        let command = Command { argv, env: merged.into_iter().map(|(k, v)| format!("{k}={v}")).collect(), workdir };
        if command.description().len() > MAX_DESCRIPTION {
            bail!("the command and its environment take more than {MAX_DESCRIPTION} bytes");
        }
        Ok(command)
    }

    /// What the guest reads from /proc/seedvm-run: records `KIND=VALUE`,
    /// each ended by a NUL.
    pub fn description(&self) -> Vec<u8> {
        let mut out = Vec::new();
        let records = self.argv.iter().map(|a| ("arg", a)).chain(self.env.iter().map(|e| ("env", e)));
        for (kind, value) in records.chain([("workdir", &self.workdir)]) {
            out.extend_from_slice(kind.as_bytes());
            out.push(b'=');
            out.extend_from_slice(value.as_bytes());
            out.push(0);
        }
        out
    }

    pub fn to_json(&self) -> Json {
        let strings = |v: &[String]| Json::Arr(v.iter().map(|s| Json::str(s.as_str())).collect());
        Json::Obj(vec![
            ("argv", strings(&self.argv)),
            ("env", strings(&self.env)),
            ("workdir", Json::str(self.workdir.as_str())),
        ])
    }

    pub fn encode(&self, e: &mut Enc) {
        for list in [&self.argv, &self.env] {
            e.u64(list.len() as u64);
            for s in list {
                e.bytes(s.as_bytes());
            }
        }
        e.bytes(self.workdir.as_bytes());
    }

    pub fn decode(d: &mut Dec) -> Result<Self> {
        let string = |d: &mut Dec| -> Result<String> { Ok(String::from_utf8(d.bytes()?.to_vec())?) };
        let list = |d: &mut Dec| -> Result<Vec<String>> { (0..d.u64()?).map(|_| string(d)).collect() };
        let (argv, env) = (list(d)?, list(d)?);
        Ok(Command { argv, env, workdir: String::from_utf8(d.bytes()?.to_vec())? })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn env_entries_replace_defaults_or_follow_them() {
        let c = Command::new(vec!["sh".into()], &["HOME=/tmp".into(), "A=b=c".into()], "/".into()).unwrap();
        assert_eq!(c.env[1], "HOME=/tmp");
        assert_eq!(c.env.last().unwrap(), "A=b=c");
        assert_eq!(c.env.len(), DEFAULT_ENV.len() + 1);
    }

    #[test]
    fn the_description_is_nul_ended_records() {
        let c = Command {
            argv: vec!["sh".into(), "-c".into(), "echo hi".into()],
            env: vec!["A=1".into()],
            workdir: "/w".into(),
        };
        assert_eq!(c.description(), b"arg=sh\0arg=-c\0arg=echo hi\0env=A=1\0workdir=/w\0");
    }

    #[test]
    fn bad_commands_are_refused() {
        assert!(Command::new(vec![], &[], "/".into()).is_err());
        assert!(Command::new(vec!["a\0b".into()], &[], "/".into()).is_err());
        assert!(Command::new(vec!["sh".into()], &["=x".into()], "/".into()).is_err());
        assert!(Command::new(vec!["sh".into()], &["X".into()], "/".into()).is_err());
        assert!(Command::new(vec!["sh".into()], &[], "relative".into()).is_err());
    }

    #[test]
    fn round_trips() {
        let c = Command::new(vec!["sh".into(), "x y".into()], &["A=1".into()], "/srv".into()).unwrap();
        let mut e = Enc::default();
        c.encode(&mut e);
        assert_eq!(Command::decode(&mut Dec::new(&e.0)).unwrap(), c);
    }
}
