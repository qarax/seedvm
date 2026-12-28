//! What a run asks the guest init to run: a command, its environment, working
//! directory and standard input, and how many nodes to make for it (the guest
//! side is kernel patch 0009 and the init's command.rs). It belongs to the
//! run: a snapshot carries it.

use anyhow::{Result, bail};

use crate::codec::{Dec, Enc};
use crate::net::MAX_NODES;
use crate::report::Json;

/// The PATH a command gets when nothing gives one (the same as docker's).
pub const DEFAULT_PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

/// The environment a command on a bare disk (`--disk`) starts with; `--env`
/// replaces or adds to it. An image (`--image`) brings its own.
pub const DEFAULT_ENV: [(&str, &str); 3] = [("PATH", DEFAULT_PATH), ("HOME", "/root"), ("LANG", "C.UTF-8")];

/// The largest description the guest can read: 4096 pages.
const MAX_DESCRIPTION: usize = 4096 * 4096;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Command {
    pub argv: Vec<String>,
    /// `KEY=VALUE`, the base environment's first.
    pub env: Vec<String>,
    pub workdir: String,
    /// The uid and gid it runs as; root without.
    pub user: Option<(u32, u32)>,
    /// What it reads from its standard input.
    pub stdin: Vec<u8>,
    /// How many nodes it finds, each with a network stack of its own on one
    /// network (net.rs); 0: it has the guest's loopback only.
    pub nodes: u8,
}

/// DEFAULT_ENV as `KEY=VALUE` entries.
pub fn default_env() -> Vec<String> {
    DEFAULT_ENV.iter().map(|(k, v)| format!("{k}={v}")).collect()
}

impl Command {
    /// Checks what the command line gave. `base` is the environment to start
    /// from (`default_env`, or an image's), and `env` holds `KEY=VALUE`
    /// entries, each replacing the base's of the same key or added after.
    pub fn new(
        argv: Vec<String>,
        base: &[String],
        env: &[String],
        workdir: String,
        user: Option<(u32, u32)>,
    ) -> Result<Self> {
        if argv.is_empty() {
            bail!("the command is empty");
        }
        if let Some(s) = argv.iter().chain(env).chain([&workdir]).find(|s| s.contains('\0')) {
            bail!("{s:?} contains a NUL byte");
        }
        if !workdir.starts_with('/') {
            bail!("--workdir {workdir:?} is not an absolute path");
        }
        let mut merged: Vec<(String, String)> = Vec::new();
        for entry in base.iter().chain(env) {
            let Some((key, value)) = entry.split_once('=').filter(|(k, _)| !k.is_empty()) else {
                bail!("--env {entry:?} is not KEY=VALUE");
            };
            match merged.iter_mut().find(|(k, _)| k == key) {
                Some(existing) => existing.1 = value.to_string(),
                None => merged.push((key.to_string(), value.to_string())),
            }
        }
        let env = merged.into_iter().map(|(k, v)| format!("{k}={v}")).collect();
        Command { argv, env, workdir, user, stdin: Vec::new(), nodes: 0 }.checked()
    }

    /// The command with `nodes` nodes to run its programs in.
    pub fn with_nodes(self, nodes: u8) -> Result<Self> {
        if !(1..=MAX_NODES).contains(&nodes) {
            bail!("a run has from 1 to {MAX_NODES} nodes, not {nodes}");
        }
        Ok(Command { nodes, ..self })
    }

    /// The command with `stdin` to read.
    pub fn with_stdin(self, stdin: Vec<u8>) -> Result<Self> {
        Command { stdin, ..self }.checked()
    }

    fn checked(self) -> Result<Self> {
        if self.description().len() > MAX_DESCRIPTION {
            bail!("the command, its environment and its standard input take more than {MAX_DESCRIPTION} bytes");
        }
        Ok(self)
    }

    /// What the guest reads from /proc/seedvm-run: records `KIND=VALUE`,
    /// each ended by a NUL (`nodes` only if there are any), and last the
    /// standard input, if there is any, as `stdin=` and everything after it.
    pub fn description(&self) -> Vec<u8> {
        let mut out = Vec::new();
        let records = self.argv.iter().map(|a| ("arg", a)).chain(self.env.iter().map(|e| ("env", e)));
        let user = self.user.map(|(uid, gid)| format!("{uid}:{gid}"));
        let nodes = (self.nodes > 0).then(|| self.nodes.to_string());
        let optional = user.iter().map(|u| ("user", u)).chain(nodes.iter().map(|n| ("nodes", n)));
        for (kind, value) in records.chain([("workdir", &self.workdir)]).chain(optional) {
            out.extend_from_slice(kind.as_bytes());
            out.push(b'=');
            out.extend_from_slice(value.as_bytes());
            out.push(0);
        }
        if !self.stdin.is_empty() {
            out.extend_from_slice(b"stdin=");
            out.extend_from_slice(&self.stdin);
        }
        out
    }

    pub fn to_json(&self) -> Json {
        let strings = |v: &[String]| Json::Arr(v.iter().map(|s| Json::str(s.as_str())).collect());
        Json::Obj(vec![
            ("argv", strings(&self.argv)),
            ("env", strings(&self.env)),
            ("workdir", Json::str(self.workdir.as_str())),
            (
                "user",
                Json::opt(self.user, |(uid, gid)| {
                    Json::Obj(vec![("uid", Json::Num(uid.into())), ("gid", Json::Num(gid.into()))])
                }),
            ),
            ("stdin_bytes", Json::Num(self.stdin.len() as u64)),
            ("nodes", Json::Num(self.nodes.into())),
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
        e.opt_u64(self.user.map(|(uid, gid)| u64::from(uid) << 32 | u64::from(gid)));
        e.bytes(&self.stdin);
        e.u8(self.nodes);
    }

    pub fn decode(d: &mut Dec) -> Result<Self> {
        let string = |d: &mut Dec| -> Result<String> { Ok(String::from_utf8(d.bytes()?.to_vec())?) };
        let list = |d: &mut Dec| -> Result<Vec<String>> { (0..d.u64()?).map(|_| string(d)).collect() };
        let (argv, env) = (list(d)?, list(d)?);
        let workdir = String::from_utf8(d.bytes()?.to_vec())?;
        let user = d.opt_u64()?.map(|v| ((v >> 32) as u32, v as u32));
        Ok(Command { argv, env, workdir, user, stdin: d.bytes()?.to_vec(), nodes: d.u8()? })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn env_entries_replace_the_base_or_follow_it() {
        let env = ["HOME=/tmp".to_string(), "A=b=c".to_string()];
        let c = Command::new(vec!["sh".into()], &default_env(), &env, "/".into(), None).unwrap();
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
            user: Some((65532, 7)),
            stdin: Vec::new(),
            nodes: 0,
        };
        let records = b"arg=sh\0arg=-c\0arg=echo hi\0env=A=1\0workdir=/w\0user=65532:7\0";
        assert_eq!(c.description(), records);
        let c = c.with_stdin(b"a\0b".to_vec()).unwrap();
        assert_eq!(c.description(), [records.as_slice(), b"stdin=a\0b"].concat());
        let nodes = c.clone().with_nodes(3).unwrap();
        assert_eq!(nodes.description(), [records.as_slice(), b"nodes=3\0stdin=a\0b"].concat());
        assert!(c.clone().with_nodes(0).is_err() && c.clone().with_nodes(16).is_err());
        assert!(c.with_stdin(vec![0; MAX_DESCRIPTION]).is_err());
    }

    #[test]
    fn bad_commands_are_refused() {
        let new = |argv: Vec<String>, env: &[String], workdir: &str| Command::new(argv, &[], env, workdir.into(), None);
        assert!(new(vec![], &[], "/").is_err());
        assert!(new(vec!["a\0b".into()], &[], "/").is_err());
        assert!(new(vec!["sh".into()], &["=x".into()], "/").is_err());
        assert!(new(vec!["sh".into()], &["X".into()], "/").is_err());
        assert!(new(vec!["sh".into()], &[], "relative").is_err());
    }

    #[test]
    fn round_trips() {
        let c =
            Command::new(vec!["sh".into(), "x y".into()], &default_env(), &["A=1".into()], "/srv".into(), Some((1, 2)))
                .and_then(|c| c.with_stdin(vec![0, 255]))
                .and_then(|c| c.with_nodes(15))
                .unwrap();
        let mut e = Enc::default();
        c.encode(&mut e);
        assert_eq!(Command::decode(&mut Dec::new(&e.0)).unwrap(), c);
    }
}
