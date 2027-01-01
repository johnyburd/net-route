// SPDX-License-Identifier: MIT
//! Unified macOS / FreeBSD backend built on the 4.4BSD `route(4)` routing
//! socket plus `sysctl(NET_RT_DUMP)`.

use std::{
    ffi::CString,
    io, mem,
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    os::unix::prelude::FromRawFd,
    sync::atomic::{AtomicU32, Ordering},
    time::Duration,
};

// Only FreeBSD's SA_ALIGN derives from sizeof(long); macOS hardcodes 4.
#[cfg(not(target_os = "macos"))]
use std::os::raw::c_long;

use async_stream::stream;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::UnixStream,
    sync::broadcast,
    task::JoinHandle,
};

use crate::platform_impl::bsd::bind::*;
use crate::{Route, RouteChange};

// Padding unit for sockaddrs inside routing socket messages.
// macOS: ROUNDUP() to 4 bytes; FreeBSD: SA_SIZE() to sizeof(long).
#[cfg(target_os = "macos")]
const SA_ALIGN: usize = 4;
#[cfg(not(target_os = "macos"))]
const SA_ALIGN: usize = mem::size_of::<c_long>();

/// The space a `sockaddr` of `sa_len` bytes occupies inside a routing socket
/// message: rounded up to `SA_ALIGN`, minimum `SA_ALIGN` (an `sa_len` of 0
/// means an empty/zero-prefix sockaddr, still takes one alignment unit).
/// Mirrors FreeBSD's `SA_SIZE()` and macOS' `ROUNDUP()`.
fn sa_size(sa_len: u8) -> usize {
    if sa_len == 0 {
        SA_ALIGN
    } else {
        ((sa_len as usize - 1) | (SA_ALIGN - 1)) + 1
    }
}

pub fn ifname_to_index(name: &str) -> Option<u32> {
    let name = CString::new(name).ok()?;
    let idx = unsafe { if_nametoindex(name.as_ptr()) };
    if idx != 0 {
        Some(idx)
    } else {
        None
    }
}

pub(crate) struct Handle {
    tx: broadcast::Sender<RouteChange>,
    listen_handle: JoinHandle<()>,
}

impl Handle {
    pub(crate) fn new() -> io::Result<Self> {
        // TODO wait until user registers a listener to open the socket
        let (tx, _) = broadcast::channel::<RouteChange>(16);

        let fd = unsafe { socket(PF_ROUTE as i32, SOCK_RAW as i32, AF_UNSPEC as i32) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let route_fd = unsafe { std::os::unix::net::UnixStream::from_raw_fd(fd) };
        route_fd.set_nonblocking(true)?;
        let tokio_fd: UnixStream = route_fd.try_into()?;

        let listen_handle = tokio::spawn(Self::listen(tx.clone(), tokio_fd));

        Ok(Self { tx, listen_handle })
    }

    pub(crate) async fn default_route(&self) -> io::Result<Option<Route>> {
        for route in self.list().await? {
            if (route.destination == Ipv4Addr::UNSPECIFIED
                || route.destination == Ipv6Addr::UNSPECIFIED)
                && route.prefix == 0
                && route.gateway != Some(IpAddr::V4(Ipv4Addr::UNSPECIFIED))
                && route.gateway != Some(IpAddr::V6(Ipv6Addr::UNSPECIFIED))
            {
                return Ok(Some(route));
            }
        }
        Ok(None)
    }

    pub(crate) fn route_listen_stream(&self) -> impl futures::Stream<Item = RouteChange> {
        let mut rx = self.tx.subscribe();
        stream! {
            loop {
                match rx.recv().await {
                    Ok(ev) => yield ev,
                    Err(e) => match e {
                        broadcast::error::RecvError::Closed => break,
                        broadcast::error::RecvError::Lagged(_) => continue,
                    }
                }
            }
        }
    }

    pub(crate) async fn delete(&self, route: &Route) -> io::Result<()> {
        add_or_del_route(route.destination, route.mask(), None, None, false).await
    }

    pub(crate) async fn add(&self, route: &Route) -> io::Result<()> {
        add_or_del_route(
            route.destination,
            route.mask(),
            route.gateway,
            route.ifindex,
            true,
        )
        .await
    }

    pub(crate) async fn list(&self) -> io::Result<Vec<Route>> {
        list_routes().await
    }

    async fn listen(tx: broadcast::Sender<RouteChange>, mut sock: UnixStream) {
        let mut buf = [0u8; 4096];
        loop {
            let read = match sock.read(&mut buf).await {
                Ok(0) => break,
                Ok(n) => n,
                // A PF_ROUTE socket does not otherwise hit EOF; on a fatal
                // read error (e.g. ENOBUFS during heavy route churn) stop the
                // listener instead of panicking or spinning.
                Err(_) => break,
            };
            if read < mem::size_of::<rt_msghdr>() {
                continue;
            }
            let hdr: &rt_msghdr = unsafe { &*(buf.as_ptr() as *const rt_msghdr) };
            if !matches!(u32::from(hdr.rtm_type), RTM_ADD | RTM_DELETE | RTM_CHANGE) {
                continue;
            }
            const HDR_SIZE: usize = mem::size_of::<rt_msghdr>();
            let msg_len = hdr.rtm_msglen as usize;
            let end = msg_len.min(read);
            if end <= HDR_SIZE {
                continue;
            }
            let route = message_to_route(hdr, &buf[HDR_SIZE..end]);

            if let Some(route) = route {
                _ = tx.send(match u32::from(hdr.rtm_type) {
                    RTM_ADD => RouteChange::Add(route),
                    RTM_DELETE => RouteChange::Delete(route),
                    _ => RouteChange::Change(route),
                });
            }
        }
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        self.listen_handle.abort();
    }
}

fn message_to_route(hdr: &rt_msghdr, msg: &[u8]) -> Option<Route> {
    let mut gateway = None;

    // check if message has no destination
    if hdr.rtm_addrs & (1 << RTAX_DST) == 0 {
        return None;
    }

    // The body of the route message (msg) is a list of `struct sockaddr`.
    // The kernel walks them in ascending RTAX order of the bits set in
    // `rtm_addrs`, each padded with sa_size().
    let mut route_addresses = [None; RTAX_MAX as usize];
    let mut offsets = [0usize; RTAX_MAX as usize];
    let mut cur_pos = 0;
    for (idx, item) in route_addresses
        .iter_mut()
        .enumerate()
        .take(RTAX_MAX as usize)
    {
        if hdr.rtm_addrs & (1 << idx) != 0 {
            let buf = &msg[cur_pos..];
            // truncated attribute: stop walking, keep everything parsed so far
            // (the old code was more lenient than bailing on the whole entry,
            // and real dumps contain claims that run past the message).
            if buf.len() < mem::size_of::<sockaddr>() {
                break;
            }
            let sa: &sockaddr = unsafe { &*(buf.as_ptr() as *const sockaddr) };
            if buf.len() < sa.sa_len as usize {
                break;
            }
            *item = Some(sa);
            offsets[idx] = cur_pos;
            cur_pos += sa_size(sa.sa_len);
        }
    }

    let destination = sa_to_ip(route_addresses[RTAX_DST as usize]?)?;

    let mut prefix = match destination {
        IpAddr::V4(_) => 32,
        IpAddr::V6(_) => 128,
    };

    // check if message has a gateway
    if hdr.rtm_addrs & (1 << RTAX_GATEWAY) != 0 {
        let gw_sa = route_addresses[RTAX_GATEWAY as usize]?;
        gateway = sa_to_ip(gw_sa);
        if let Some(IpAddr::V6(v6gw)) = gateway {
            // unicast link local start with FE80::
            let is_unicast_ll = v6gw.segments()[0] == 0xfe80;
            // v6 multicast starts with FF
            let is_multicast = v6gw.octets()[0] == 0xff;
            // lower 4 bit of byte1 encode the multicast scope
            let multicast_scope = v6gw.octets()[1] & 0x0f;
            // scope 1 is interface/node-local. scope 2 is link-local
            // RFC4291, Sec. 2.7 for the gory details
            if is_unicast_ll || (is_multicast && (multicast_scope == 1 || multicast_scope == 2)) {
                // some kernels encode the scope_id of the v6 address in
                // byte 2 & 3 of the gateway IP, if it's unicast link_local, or
                // multicast with interface-local or link-local scope. Zero those
                // two bytes to get the real gateway address
                let segs = v6gw.segments();
                gateway = Some(IpAddr::V6(Ipv6Addr::new(
                    segs[0], 0, segs[2], segs[3], segs[4], segs[5], segs[6], segs[7],
                )))
            }
        }
    }

    // check if message has netmask
    if hdr.rtm_addrs & (1 << RTAX_NETMASK) != 0 {
        match route_addresses[RTAX_NETMASK as usize] {
            None => prefix = 0,
            // a 0 prefixlen is encoded as having an sa_len of 0
            Some(sa) if sa.sa_len == 0 => prefix = 0,
            Some(_) => {
                // Do NOT require the mask to be a full sockaddr_in/sockaddr_in6.
                // macOS dumps RTF_CLONING routes (e.g. interface routes the
                // kernel marks cloning) with a short radix-style mask -
                // { sa_len ~7, sa_family 0xff, mask bytes } - instead of a
                // sockaddr_in. The mask's address bytes still begin where a
                // sockaddr_in's s_addr (offset 4) / sockaddr_in6's sin6_addr
                // (offset 8) would, so read them positionally out of the raw
                // message. This reproduces the pre-unification behaviour
                // (which blind-transmuted) without reading past the buffer:
                // any mask bytes the old code could see we still honor; bytes
                // past the message end fall back to the default prefix.
                let off = match destination {
                    IpAddr::V4(_) => 4usize,
                    IpAddr::V6(_) => 8usize,
                };
                let start = offsets[RTAX_NETMASK as usize] + off;
                match destination {
                    IpAddr::V4(_) if start + 4 <= msg.len() => {
                        let b: [u8; 4] = msg[start..start + 4].try_into().unwrap();
                        prefix = u32::from_be_bytes(b).leading_ones() as u8;
                    }
                    IpAddr::V6(_) if start + 16 <= msg.len() => {
                        let b: [u8; 16] = msg[start..start + 16].try_into().unwrap();
                        prefix = u128::from_be_bytes(b).leading_ones() as u8;
                    }
                    // mask field would run past the message: keep default
                    _ => {}
                }
            }
        }
    }

    Some(Route {
        destination,
        prefix,
        gateway,
        ifindex: Some(hdr.rtm_index as u32),
    })
}

#[repr(C)]
#[derive(Clone, Copy)]
#[allow(non_camel_case_types)]
struct m_rtmsg {
    hdr: rt_msghdr,
    attrs: [u8; 256],
}

fn sa_to_ip(sa: &sockaddr) -> Option<IpAddr> {
    match u32::from(sa.sa_family) {
        AF_INET => {
            assert!(sa.sa_len as usize >= mem::size_of::<sockaddr_in>());
            let inet: &sockaddr_in = unsafe { std::mem::transmute(sa) };
            let octets: [u8; 4] = inet.sin_addr.s_addr.to_ne_bytes();
            Some(IpAddr::from(octets))
        }
        AF_INET6 => {
            assert!(sa.sa_len as usize >= mem::size_of::<sockaddr_in6>());
            let inet6: &sockaddr_in6 = unsafe { std::mem::transmute(sa) };
            let octets: [u8; 16] = unsafe { inet6.sin6_addr.__u6_addr.__u6_addr8 };
            Some(IpAddr::from(octets))
        }
        // AF_LINK gateway (interface-only route) carries no IP; the interface
        // index is available via rtm_index / sdl_index.
        _ => None,
    }
}

#[allow(dead_code)] // currently unused but lets leave it in since it might come in handy
fn sa_to_link(sa: &sockaddr) -> Option<(Option<[u8; 6]>, u16)> {
    match u32::from(sa.sa_family) {
        AF_LINK => {
            assert!(sa.sa_len as usize >= mem::size_of::<sockaddr_dl>());
            let sa_dl: &sockaddr_dl = unsafe { std::mem::transmute(sa) };
            let ifindex = sa_dl.sdl_index;
            let mac = if sa_dl.sdl_alen == 6 {
                let i = sa_dl.sdl_nlen as usize;

                #[allow(clippy::identity_op)]
                let a = sa_dl.sdl_data[i + 0] as u8;
                let b = sa_dl.sdl_data[i + 1] as u8;
                let c = sa_dl.sdl_data[i + 2] as u8;
                let d = sa_dl.sdl_data[i + 3] as u8;
                let e = sa_dl.sdl_data[i + 4] as u8;
                let f = sa_dl.sdl_data[i + 5] as u8;
                Some([a, b, c, d, e, f])
            } else {
                None
            };
            Some((mac, ifindex))
        }
        _ => None,
    }
}

/// Write a sockaddr_in / sockaddr_in6 at `offset` in the message body, return
/// the new (sa_size-aligned) offset. Padding bytes stay zero (`attrs` is
/// zero-initialised; after a 28-byte sockaddr_in6 on FreeBSD the 4 bytes of
/// padding to the next 8-byte boundary must exist and be zero).
fn write_sockaddr_in(rtmsg: &mut m_rtmsg, offset: usize, addr: IpAddr) -> usize {
    match addr {
        IpAddr::V4(addr) => {
            let sa_len = mem::size_of::<sockaddr_in>();
            let sa_in = sockaddr_in {
                sin_len: sa_len as u8,
                sin_family: AF_INET as u8,
                sin_port: 0,
                sin_addr: in_addr {
                    s_addr: u32::from_ne_bytes(addr.octets()),
                },
                sin_zero: [0i8; 8],
            };
            let sa_ptr = &sa_in as *const sockaddr_in as *const u8;
            let sa_bytes = unsafe { std::slice::from_raw_parts(sa_ptr, sa_len) };
            rtmsg.attrs[offset..offset + sa_len].copy_from_slice(sa_bytes);
            offset + sa_size(sa_len as u8)
        }
        IpAddr::V6(addr) => {
            let sa_len = mem::size_of::<sockaddr_in6>();
            let sa_in = sockaddr_in6 {
                sin6_len: sa_len as u8,
                sin6_family: AF_INET6 as u8,
                sin6_port: 0,
                sin6_flowinfo: 0,
                sin6_addr: in6_addr {
                    __u6_addr: unsafe {
                        std::mem::transmute::<[u8; 16], in6_addr__bindgen_ty_1>(addr.octets())
                    },
                },
                sin6_scope_id: 0,
            };
            let sa_ptr = &sa_in as *const sockaddr_in6 as *const u8;
            let sa_bytes = unsafe { std::slice::from_raw_parts(sa_ptr, sa_len) };
            rtmsg.attrs[offset..offset + sa_len].copy_from_slice(sa_bytes);
            offset + sa_size(sa_len as u8)
        }
    }
}

/// Write an index-only AF_LINK `sockaddr_dl` at `offset` in the message body,
/// and return the new (sa_size-aligned) offset.
fn write_link_addr(rtmsg: &mut m_rtmsg, offset: usize, ifindex: u32) -> usize {
    // zeroed + assign: sdl_data is [i8; 12] on macOS and [i8; 46] on FreeBSD,
    // and both layouts keep changing around that; only len/family/index matter.
    let mut sdl: sockaddr_dl = unsafe { mem::zeroed() };
    sdl.sdl_len = mem::size_of::<sockaddr_dl>() as u8;
    sdl.sdl_family = AF_LINK as u8;
    sdl.sdl_index = ifindex as u16;

    let sa_len = mem::size_of::<sockaddr_dl>();
    let sa_ptr = &sdl as *const sockaddr_dl as *const u8;
    let sa_bytes = unsafe { std::slice::from_raw_parts(sa_ptr, sa_len) };
    rtmsg.attrs[offset..offset + sa_len].copy_from_slice(sa_bytes);

    offset + sa_size(sdl.sdl_len)
}

/// Sequence numbers for messages written to a routing socket. The per-process
/// seed keeps this process' sequence numbers disjoint from other processes'
fn next_route_seq() -> i32 {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let seed = (std::process::id() as u32).rotate_left(8) ^ 0x9e37_79b9;
    seed.wrapping_add(SEQ.fetch_add(1, Ordering::Relaxed)) as i32
}

async fn add_or_del_route(
    dst: IpAddr,
    dst_mask: IpAddr,
    gateway: Option<IpAddr>,
    ifindex: Option<u32>,
    add: bool,
) -> io::Result<()> {
    let mut rtm_flags = RTF_STATIC | RTF_UP;
    // An AF_LINK gateway (interface-only route) is not an RTF_GATEWAY route.
    if gateway.is_some() {
        rtm_flags |= RTF_GATEWAY;
    }

    // `rtm_addrs` is a presence bitmap: the kernel walks the message body in
    // ascending RTAX order of the bits set here, so every flag needs a matching
    // sockaddr written below (dst, gateway, netmask, interface) and a flag
    // without one shifts every attribute that follows it. Only claim attributes
    // that are actually present.
    let link_gate = if add && gateway.is_none() {
        ifindex
    } else {
        None
    };

    let mut rtm_addrs = RTA_DST | RTA_NETMASK;
    if gateway.is_some() || link_gate.is_some() {
        rtm_addrs |= RTA_GATEWAY;
    }
    if gateway.is_some() && ifindex.is_some() {
        rtm_addrs |= RTA_IFP;
    }

    let rtm_type = if add { RTM_ADD } else { RTM_DELETE };

    let my_pid = std::process::id() as i32;
    let my_seq = next_route_seq();

    let mut rtmsg = m_rtmsg {
        // rt_msghdr's exact field set differs slightly between macOS and
        // FreeBSD (spare field vs rtm_use/rtm_fmask naming, rtm_inits width);
        // zero-init then assign only the fields both share, casting to each
        // field's own type.
        hdr: unsafe { mem::zeroed() },
        attrs: [0u8; 256],
    };
    rtmsg.hdr.rtm_version = RTM_VERSION as u8;
    rtmsg.hdr.rtm_type = rtm_type as u8;
    rtmsg.hdr.rtm_index = 0;
    // rtm_flags/rtm_addrs are `int` in rt_msghdr on both platforms; the
    // RTF_/RTA_ constants bindgen emits are u32.
    rtmsg.hdr.rtm_flags = rtm_flags as i32;
    rtmsg.hdr.rtm_addrs = rtm_addrs as i32;
    rtmsg.hdr.rtm_pid = my_pid;
    rtmsg.hdr.rtm_seq = my_seq;

    let mut attr_offset = 0;

    attr_offset = write_sockaddr_in(&mut rtmsg, attr_offset, dst);

    if let Some(gateway) = gateway {
        attr_offset = write_sockaddr_in(&mut rtmsg, attr_offset, gateway);
    } else if let Some(ifindex) = link_gate {
        // The interface's link-layer address goes in the gateway slot
        attr_offset = write_link_addr(&mut rtmsg, attr_offset, ifindex);
    }

    attr_offset = write_sockaddr_in(&mut rtmsg, attr_offset, dst_mask);

    // Interface qualifier follows the netmask because RTAX_IFP sorts after RTAX_NETMASK.
    if let (Some(_), Some(ifindex)) = (gateway, ifindex) {
        attr_offset = write_link_addr(&mut rtmsg, attr_offset, ifindex);
    }

    let msg_len = mem::size_of::<rt_msghdr>() + attr_offset;
    assert!(msg_len <= mem::size_of::<m_rtmsg>());
    rtmsg.hdr.rtm_msglen = msg_len as u16;

    let fd = unsafe { socket(PF_ROUTE as i32, SOCK_RAW as i32, AF_UNSPEC as i32) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }

    let slice = {
        let ptr = &rtmsg as *const m_rtmsg as *const u8;
        let len = rtmsg.hdr.rtm_msglen as usize;
        unsafe { std::slice::from_raw_parts(ptr, len) }
    };
    let route_fd = unsafe { std::os::unix::net::UnixStream::from_raw_fd(fd) };
    route_fd.set_nonblocking(true)?;
    let mut f: UnixStream = route_fd.try_into()?;

    f.write_all(slice).await?;

    // Read until the kernel's reply for our message arrives. With
    // SO_USELOOPBACK at its default the socket first receives a copy of our
    // own write; the actual reply is marked RTF_DONE (see route(4) and
    // route_get_ack() in FreeBSD's sbin/route/route.c - identical protocol on
    // macOS). Broadcasts triggered by our own change carry no DONE and must
    // not end the wait either.
    let mut buf = [0u8; 4096];
    for _ in 0..64 {
        let read = tokio::time::timeout(Duration::from_secs(5), f.read(&mut buf))
            .await
            .map_err(|_| {
                io::Error::new(io::ErrorKind::TimedOut, "timed out waiting for route ack")
            })??;

        if read < mem::size_of::<rt_msghdr>() {
            continue;
        }

        let rt_hdr: &rt_msghdr = unsafe { &*(buf.as_ptr() as *const rt_msghdr) };

        if rt_hdr.rtm_seq != my_seq {
            continue;
        }
        if rt_hdr.rtm_pid != 0 && rt_hdr.rtm_pid != my_pid {
            continue;
        }
        // an error reply is decisive even if a kernel omits RTF_DONE
        if rt_hdr.rtm_errno != 0 {
            return Err(code_to_error(rt_hdr.rtm_errno));
        }
        if (rt_hdr.rtm_flags as u32) & RTF_DONE != 0 {
            return Ok(());
        }
    }

    Err(io::Error::other(
        "route ack not found within 64 routing socket messages",
    ))
}

fn try_get_msg_buf() -> io::Result<(Vec<u8>, usize)> {
    const MAX_RETRYS: usize = 3;

    for _ in 0..MAX_RETRYS {
        let mut mib: [u32; 6] = [0; 6];
        let mut len = 0;

        mib[0] = CTL_NET;
        mib[1] = PF_ROUTE;
        mib[2] = 0;
        mib[3] = 0; // family: ipv4 & ipv6
        mib[4] = NET_RT_DUMP;
        // mib[5] flags: 0

        // see: https://github.com/golang/net/blob/ec05fdcd71141c885f3fb84c41d1c692f094ccbe/route/route.go#L126
        if unsafe {
            sysctl(
                &mut mib as *mut _ as *mut _,
                6,
                std::ptr::null_mut(),
                &mut len,
                std::ptr::null_mut(),
                0,
            )
        } < 0
        {
            return Err(io::Error::last_os_error());
        }

        let mut msgs_buf: Vec<u8> = vec![0; len];

        if unsafe {
            sysctl(
                &mut mib as *mut _ as *mut _,
                6,
                msgs_buf.as_mut_ptr() as _,
                &mut len,
                std::ptr::null_mut(),
                0,
            )
        } < 0
        {
            // retry: the table can grow between the size probe and the fetch
            continue;
        } else {
            return Ok((msgs_buf, len));
        }
    }

    Err(io::Error::other("Failed to get routing table"))
}

async fn list_routes() -> io::Result<Vec<Route>> {
    let (mut msgs_buf, len) = try_get_msg_buf()?;

    let mut routes = vec![];
    let mut offset = 0;

    // Note: we need to check against the `len` that `sysctl` returned which might
    // be smaller than the size of `msgs_buf`
    while offset + mem::size_of::<rt_msghdr>() <= len {
        let buf = &mut msgs_buf[offset..];

        assert!(buf.len() >= mem::size_of::<rt_msghdr>());

        let rt_hdr = unsafe { &*buf.as_ptr().cast::<rt_msghdr>() };
        assert_eq!(rt_hdr.rtm_version as u32, RTM_VERSION);
        if rt_hdr.rtm_errno != 0 {
            return Err(code_to_error(rt_hdr.rtm_errno));
        }

        let msg_len = rt_hdr.rtm_msglen as usize;
        if msg_len == 0 || offset + msg_len > len {
            break;
        }
        offset += msg_len;

        // macOS keeps cloned routes in the dump; FreeBSD removed route cloning
        // (and the RTF_WASCLONED flag) entirely.
        #[cfg(target_os = "macos")]
        if rt_hdr.rtm_flags as u32 & RTF_WASCLONED != 0 {
            continue;
        }

        let rt_msg = &mut buf[mem::size_of::<rt_msghdr>()..msg_len];

        if let Some(route) = message_to_route(rt_hdr, rt_msg) {
            routes.push(route);
        }
    }

    Ok(routes)
}

/// `rtm_errno` carries plain BSD errno(2) values on both macOS and FreeBSD
/// (the tables agree on every value we map here).
fn code_to_error(err: i32) -> io::Error {
    let kind = match err {
        1 => io::ErrorKind::PermissionDenied,    // EPERM
        3 => io::ErrorKind::NotFound,            // ESRCH
        17 => io::ErrorKind::AlreadyExists,      // EEXIST
        51 => io::ErrorKind::NetworkUnreachable, // ENETUNREACH
        55 => io::ErrorKind::OutOfMemory,        // ENOBUFS
        65 => io::ErrorKind::HostUnreachable,    // EHOSTUNREACH
        3436 => io::ErrorKind::OutOfMemory,      // ENOBUFS (seen on macOS)
        _ => io::ErrorKind::Other,
    };

    io::Error::new(kind, format!("rtm_errno {}", err))
}
