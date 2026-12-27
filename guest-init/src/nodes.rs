//! The network between nodes (`seedvm run --nodes N`; the VMM's side is
//! net.rs, the kernel's is patch 0012).
//!
//! Each node is a network namespace of its own, with its loopback and an
//! `eth0` at 10.0.0.N: one end of a veth pair. The other ends are the ports of
//! a bridge in the namespace the command starts in, which has 10.0.0.254
//! there, so the command reaches every node. The port of node N is in device
//! group N: that is how the kernel knows which nodes a frame goes between
//! when it asks the VMM whether the frame passes.
//!
//! A namespace lasts while something holds it, so each is mounted at
//! /run/netns/nodeN, where ip-netns and nsenter look for one too. The command
//! puts a program in a node with /run/seedvm/node (bin/node.rs), which is
//! this initramfs's /node.

use std::ffi::{CStr, CString};
use std::fs::File;
use std::os::fd::AsRawFd;

/// The bridge, and its host number in 10.0.0.0/24.
const BRIDGE: &CStr = c"nodes";
const OUTSIDE: u8 = 254;
/// A node's own end of its link.
const INSIDE: &CStr = c"eth0";

// rtnetlink, from linux/netlink.h, linux/rtnetlink.h, linux/if_link.h and
// linux/veth.h.
const RTM_NEWLINK: u16 = 16;
const RTM_GETLINK: u16 = 18;
const NLMSG_ERROR: u16 = 2;
const NLM_F_REQUEST: u16 = 0x1;
const NLM_F_ACK: u16 = 0x4;
const NLM_F_EXCL: u16 = 0x200;
const NLM_F_CREATE: u16 = 0x400;
const IFLA_ADDRESS: u16 = 1;
const IFLA_IFNAME: u16 = 3;
const IFLA_MASTER: u16 = 10;
const IFLA_LINKINFO: u16 = 18;
const IFLA_GROUP: u16 = 27;
const IFLA_NET_NS_FD: u16 = 28;
const IFLA_INFO_KIND: u16 = 1;
const IFLA_INFO_DATA: u16 = 2;
const VETH_INFO_PEER: u16 = 1;
/// The sizes of struct nlmsghdr and struct ifinfomsg.
const HEADER: usize = 16;
const IFINFO: usize = 16;

fn check(rc: libc::c_int, what: &str) {
    assert!(rc == 0, "{what}: {}", std::io::Error::last_os_error());
}

/// A request about a link: a header, an ifinfomsg of zeros (the link is
/// named by an attribute, and of no family) and attributes.
struct Request(Vec<u8>);

/// What the kernel answers: the type of its message, and the error in it if
/// it is an error message (0: none, the request is done).
struct Answer {
    kind: u16,
    error: i32,
}

impl Request {
    fn new(kind: u16, flags: u16) -> Self {
        let mut message = vec![0u8; HEADER + IFINFO];
        message[4..6].copy_from_slice(&kind.to_ne_bytes());
        message[6..8].copy_from_slice(&(NLM_F_REQUEST | flags).to_ne_bytes());
        Request(message)
    }

    /// A request to make a link.
    fn new_link() -> Self {
        Request::new(RTM_NEWLINK, NLM_F_ACK | NLM_F_CREATE | NLM_F_EXCL)
    }

    /// Adds an attribute: its length and kind, the value, and padding to
    /// four bytes.
    fn attr(&mut self, kind: u16, value: &[u8]) {
        self.0.extend_from_slice(&((4 + value.len()) as u16).to_ne_bytes());
        self.0.extend_from_slice(&kind.to_ne_bytes());
        self.0.extend_from_slice(value);
        self.0.resize(self.0.len().next_multiple_of(4), 0);
    }

    /// Adds an attribute that holds what `fill` adds.
    fn nest(&mut self, kind: u16, fill: impl FnOnce(&mut Self)) {
        let start = self.0.len();
        self.attr(kind, &[]);
        fill(self);
        let len = (self.0.len() - start) as u16;
        self.0[start..start + 2].copy_from_slice(&len.to_ne_bytes());
    }

    /// Sends it to the kernel of the namespace this process is in, and
    /// waits for the answer.
    fn send(mut self, what: &str) -> Answer {
        let len = self.0.len() as u32;
        self.0[..4].copy_from_slice(&len.to_ne_bytes());
        let mut answer = [0u8; 256];
        // SAFETY: a socket of this function's own; the buffers outlive the calls.
        let got = unsafe {
            let fd = libc::socket(libc::AF_NETLINK, libc::SOCK_RAW | libc::SOCK_CLOEXEC, libc::NETLINK_ROUTE);
            assert!(fd >= 0, "a netlink socket: {}", std::io::Error::last_os_error());
            let sent = libc::send(fd, self.0.as_ptr().cast(), self.0.len(), 0);
            assert!(sent == self.0.len() as isize, "{what}: send: {}", std::io::Error::last_os_error());
            let got = libc::recv(fd, answer.as_mut_ptr().cast(), answer.len(), 0);
            libc::close(fd);
            got
        };
        // Only its beginning is read: a longer answer is cut short.
        assert!(got >= (HEADER + 4) as isize, "{what}: the kernel answered {got} bytes");
        Answer {
            kind: u16::from_ne_bytes([answer[4], answer[5]]),
            error: i32::from_ne_bytes(answer[HEADER..HEADER + 4].try_into().unwrap()),
        }
    }

    /// Sends a request that is answered with how it went.
    fn make(self, what: &str) {
        let Answer { kind, error } = self.send(what);
        assert!(kind == NLMSG_ERROR, "{what}: the kernel answered with a message of type {kind}");
        assert!(error == 0, "{what}: {}", std::io::Error::from_raw_os_error(-error));
    }
}

/// Returns once a link that has just come up carries frames. A link drops
/// what it is given to send until the kernel has done its work for a carrier
/// that came on, which it leaves for later; but before it answers a request
/// for a link, it does that link's (rtnl_getlink).
fn settle(name: &CStr) {
    let what = format!("asking for {}", name.to_string_lossy());
    let mut get = Request::new(RTM_GETLINK, 0);
    get.attr(IFLA_IFNAME, name.to_bytes_with_nul());
    let Answer { kind, error } = get.send(&what);
    assert!(kind == RTM_NEWLINK, "{what}: {}", std::io::Error::from_raw_os_error(-error));
}

/// An ifreq that names the link `name`.
fn request(name: &CStr) -> libc::ifreq {
    // SAFETY: ifreq is plain data.
    let mut req: libc::ifreq = unsafe { std::mem::zeroed() };
    for (dst, src) in req.ifr_name.iter_mut().zip(name.to_bytes_with_nul()) {
        *dst = *src as libc::c_char;
    }
    req
}

/// A socket for the ioctls on the links of the namespace this process is in,
/// given to `with`.
fn with_socket(with: impl FnOnce(libc::c_int)) {
    // SAFETY: a socket used for `with`'s ioctls only, then closed.
    unsafe {
        let fd = libc::socket(libc::AF_INET, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0);
        assert!(fd >= 0, "socket: {}", std::io::Error::last_os_error());
        with(fd);
        libc::close(fd);
    }
}

/// Sets IFF_UP on a link (the kernel then gives lo 127.0.0.1/8).
pub fn link_up(name: &CStr) {
    with_socket(|fd| {
        let mut req = request(name);
        let name = name.to_string_lossy();
        // SAFETY: the ifreq outlives the calls, and holds flags once the first returns.
        unsafe {
            check(libc::ioctl(fd, libc::SIOCGIFFLAGS as libc::Ioctl, &mut req), &format!("SIOCGIFFLAGS {name}"));
            req.ifr_ifru.ifru_flags |= libc::IFF_UP as libc::c_short;
            check(libc::ioctl(fd, libc::SIOCSIFFLAGS as libc::Ioctl, &req), &format!("SIOCSIFFLAGS {name}"));
        }
    });
}

/// Gives a link 10.0.0.`host`/24.
fn set_address(name: &CStr, host: u8) {
    let ip = |octets: [u8; 4]| libc::sockaddr_in {
        sin_family: libc::AF_INET as libc::sa_family_t,
        sin_port: 0,
        sin_addr: libc::in_addr { s_addr: u32::from_ne_bytes(octets) },
        sin_zero: [0; 8],
    };
    with_socket(|fd| {
        for (ioctl, what, address) in [
            (libc::SIOCSIFADDR, "SIOCSIFADDR", ip([10, 0, 0, host])),
            (libc::SIOCSIFNETMASK, "SIOCSIFNETMASK", ip([255, 255, 255, 0])),
        ] {
            let mut req = request(name);
            // SAFETY: a sockaddr_in fits in the ifreq's sockaddr, where the
            // kernel reads an address of the family AF_INET.
            unsafe {
                std::ptr::write((&raw mut req.ifr_ifru).cast::<libc::sockaddr_in>(), address);
                check(libc::ioctl(fd, ioctl as libc::Ioctl, &req), &format!("{what} {}", name.to_string_lossy()));
            }
        }
    });
}

/// Moves this process to the network namespace `namespace` is.
fn enter(namespace: &File) {
    // SAFETY: a descriptor of a namespace, open for the call.
    check(unsafe { libc::setns(namespace.as_raw_fd(), libc::CLONE_NEWNET) }, "setns");
}

/// The namespace this process is in.
fn here() -> File {
    File::open("/proc/self/ns/net").expect("/proc/self/ns/net")
}

/// Before the root filesystem becomes this process's root: puts the
/// initramfs's /node at /run/seedvm/node in it.
pub fn install_helper() {
    let (dir, helper) = (c"/newroot/run/seedvm", c"/newroot/run/seedvm/node");
    // SAFETY: NUL-terminated paths; a bind mount has no filesystem type or data.
    unsafe {
        check(libc::mkdir(dir.as_ptr(), 0o755), "mkdir /run/seedvm");
        File::create(helper.to_str().unwrap()).expect("creating /run/seedvm/node");
        let rc = libc::mount(c"/node".as_ptr(), helper.as_ptr(), std::ptr::null(), libc::MS_BIND, std::ptr::null());
        check(rc, "mounting /node on /run/seedvm/node");
    }
}

/// Makes `nodes` nodes, and the network between them and this namespace.
pub fn up(nodes: u8) {
    let outside = here();
    let mut bridge = Request::new_link();
    bridge.attr(IFLA_IFNAME, BRIDGE.to_bytes_with_nul());
    bridge.nest(IFLA_LINKINFO, |info| info.attr(IFLA_INFO_KIND, b"bridge"));
    bridge.make("making the bridge");
    set_address(BRIDGE, OUTSIDE);
    link_up(BRIDGE);
    // SAFETY: a NUL-terminated name.
    let bridge = unsafe { libc::if_nametoindex(BRIDGE.as_ptr()) };
    assert!(bridge != 0, "the bridge has no index: {}", std::io::Error::last_os_error());

    // SAFETY: a NUL-terminated path.
    check(unsafe { libc::mkdir(c"/run/netns".as_ptr(), 0o755) }, "mkdir /run/netns");
    for n in 1..=nodes {
        // A namespace of its own, which the mount keeps.
        let kept = CString::new(format!("/run/netns/node{n}")).unwrap();
        File::create(kept.to_str().unwrap()).expect("creating a node's file in /run/netns");
        // SAFETY: NUL-terminated paths; a bind mount has no filesystem type or data.
        unsafe {
            check(libc::unshare(libc::CLONE_NEWNET), "unshare");
            let source = c"/proc/self/ns/net".as_ptr();
            let rc = libc::mount(source, kept.as_ptr(), std::ptr::null(), libc::MS_BIND, std::ptr::null());
            check(rc, &format!("mounting node {n}'s namespace"));
        }
        link_up(c"lo");
        let inside = here();

        // The pair: the bridge's port out here, the node's end in there.
        enter(&outside);
        let port = CString::new(format!("node{n}")).unwrap();
        let mut pair = Request::new_link();
        pair.attr(IFLA_IFNAME, port.to_bytes_with_nul());
        pair.attr(IFLA_GROUP, &u32::from(n).to_ne_bytes());
        pair.attr(IFLA_MASTER, &bridge.to_ne_bytes());
        pair.nest(IFLA_LINKINFO, |info| {
            info.attr(IFLA_INFO_KIND, b"veth");
            info.nest(IFLA_INFO_DATA, |data| {
                data.nest(VETH_INFO_PEER, |peer| {
                    peer.0.extend_from_slice(&[0; IFINFO]);
                    peer.attr(IFLA_IFNAME, INSIDE.to_bytes_with_nul());
                    peer.attr(IFLA_ADDRESS, &[2, 0, 0, 0, 0, n]);
                    peer.attr(IFLA_NET_NS_FD, &(inside.as_raw_fd() as u32).to_ne_bytes());
                });
            });
        });
        pair.make(&format!("making node {n}'s link"));
        link_up(&port);

        enter(&inside);
        set_address(INSIDE, n);
        link_up(INSIDE);
        settle(INSIDE);
        enter(&outside);
        settle(&port);
    }
    // Its carrier came on with its first port's.
    settle(BRIDGE);
    println!("seedvm-init: {nodes} nodes, 10.0.0.1 to 10.0.0.{nodes}, and 10.0.0.{OUTSIDE} here");
}
