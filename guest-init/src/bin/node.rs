//! `/run/seedvm/node N COMMAND [ARGS...]`: runs COMMAND in node N of a run
//! with nodes (`seedvm run --nodes`), that is in the node's network
//! namespace: with its addresses, its ports and its loopback, and everything
//! else as it is here. It does what `nsenter --net=/run/netns/nodeN` does,
//! for an image that has no nsenter, and like it needs root.
//!
//! When it cannot run the command it exits as `env` does: with 125 if that
//! is its own failure, 126 if the command cannot be executed, and 127 if
//! there is none.

use std::fs::File;
use std::io::ErrorKind;
use std::os::fd::AsRawFd;
use std::os::unix::process::CommandExt;
use std::process::{Command, exit};

fn main() {
    let args: Vec<_> = std::env::args_os().collect();
    let [_, node, command, rest @ ..] = args.as_slice() else {
        eprintln!("usage: node N COMMAND [ARGS...]");
        exit(125);
    };
    let Some(node) = node.to_str().and_then(|n| n.parse::<u8>().ok()) else {
        eprintln!("node: {} is not a node's number", node.to_string_lossy());
        exit(125);
    };
    let namespace = match File::open(format!("/run/netns/node{node}")) {
        Ok(file) => file,
        Err(e) => {
            eprintln!("node: the run has no node {node} (seedvm run --nodes): {e}");
            exit(125);
        }
    };
    // SAFETY: a descriptor of a network namespace, open for the call.
    if unsafe { libc::setns(namespace.as_raw_fd(), libc::CLONE_NEWNET) } != 0 {
        eprintln!("node: entering node {node}: {}", std::io::Error::last_os_error());
        exit(125);
    }
    let error = Command::new(command).args(rest).exec();
    eprintln!("node: {}: {error}", command.to_string_lossy());
    exit(if error.kind() == ErrorKind::NotFound { 127 } else { 126 });
}
