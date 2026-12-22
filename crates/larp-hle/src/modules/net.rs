//! A console without a network cable: the title reaches loopback only.
//!
//! Every way out of Winsock and WinHTTP a title can import or look up by
//! name is vetted here; the rest of both DLLs is the host's own.
//!
//! * Connects (also by name, by list, `ConnectEx` from `WSAIoctl`) and
//!   datagram sends to anything but 127.0.0.0/8 and ::1 fail with
//!   `WSAENETUNREACH`.
//! * Forward lookups other than `localhost` and IP literals fail with
//!   `WSAHOST_NOT_FOUND`; reverse lookups of other addresses come back
//!   numeric, or fail if a name is required, as with no network.
//! * `WinHttpConnect` to a host that is not loopback fails with
//!   `ERROR_WINHTTP_CANNOT_CONNECT`, so no request (or WebSocket) handle can
//!   exist for one. Proxies are off and proxy auto-detection (WPAD, PAC
//!   downloads) fails with `ERROR_WINHTTP_AUTODETECTION_FAILED`.
//! * A bind to all interfaces is narrowed to loopback, so nothing on the
//!   network can connect in.
#![allow(non_snake_case)]
#![allow(clippy::not_unsafe_ptr_arg_deref)]
#![allow(clippy::too_many_arguments)]

use std::collections::{HashMap, VecDeque};
use std::ffi::{CStr, c_char, c_void};
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Condvar, LazyLock, Mutex};

use windows_sys::Win32::Foundation::{ERROR_INSUFFICIENT_BUFFER, ERROR_INVALID_PARAMETER, SetLastError};

use crate::modules::files::host;
use crate::{HleExport, HleModule, hle_export};

const SOCKET_ERROR: i32 = -1;
const INVALID_SOCKET: Socket = !0;
const WSAEINVAL: i32 = 10022;
const WSAEADDRNOTAVAIL: i32 = 10049;
const WSAENETUNREACH: i32 = 10051;
const WSASERVICE_NOT_FOUND: i32 = 10108;
const WSAHOST_NOT_FOUND: i32 = 11001;
const ERROR_WINHTTP_CANNOT_CONNECT: u32 = 12029;
const ERROR_WINHTTP_HEADER_NOT_FOUND: u32 = 12150;
const ERROR_WINHTTP_AUTODETECTION_FAILED: u32 = 12180;
const AF_INET: u16 = 2;
const AF_INET6: u16 = 23;
const NI_NUMERICHOST: i32 = 0x02;
const NI_NAMEREQD: i32 = 0x04;
const SIO_GET_EXTENSION_FUNCTION_POINTER: u32 = 0xC800_0006;
const SIO_GET_MULTIPLE_EXTENSION_FUNCTION_POINTER: u32 = 0xC800_0024;
const WINHTTP_ACCESS_TYPE_NO_PROXY: u32 = 1;
const WINHTTP_FLAG_ASYNC: u32 = 0x1000_0000;
const WINHTTP_OPTION_PROXY: u32 = 38;
const WINHTTP_OPTION_CONTEXT_VALUE: u32 = 45;
const WINHTTP_CALLBACK_STATUS_HANDLE_CLOSING: u32 = 0x0000_0800;
const WINHTTP_CALLBACK_STATUS_HEADERS_AVAILABLE: u32 = 0x0002_0000;
const WINHTTP_CALLBACK_STATUS_DATA_AVAILABLE: u32 = 0x0004_0000;
const WINHTTP_CALLBACK_STATUS_READ_COMPLETE: u32 = 0x0008_0000;
const WINHTTP_CALLBACK_STATUS_WRITE_COMPLETE: u32 = 0x0010_0000;
const WINHTTP_CALLBACK_STATUS_SENDREQUEST_COMPLETE: u32 = 0x0040_0000;
const WINHTTP_QUERY_CONTENT_TYPE: u32 = 1;
const WINHTTP_QUERY_CONTENT_LENGTH: u32 = 5;
const WINHTTP_QUERY_STATUS_CODE: u32 = 19;
const WINHTTP_QUERY_STATUS_TEXT: u32 = 20;
const WINHTTP_QUERY_RAW_HEADERS_CRLF: u32 = 22;
const WINHTTP_QUERY_FLAG_NUMBER: u32 = 0x2000_0000;
const WINHTTP_QUERY_MODIFIER_MASK: u32 = 0xFFFF_0000;

#[repr(C)]
#[derive(Clone, Copy, PartialEq, Eq)]
struct Guid(u32, u16, u16, [u8; 8]);

const WSAID_CONNECTEX: Guid = Guid(
    0x25a2_07b9,
    0xddf3,
    0x4660,
    [0x8e, 0xe9, 0x76, 0xe5, 0x8c, 0x74, 0x06, 0x3e],
);
const WSAID_WSASENDMSG: Guid = Guid(
    0xa441_e712,
    0x754f,
    0x43ca,
    [0x84, 0xa7, 0x0d, 0xee, 0x44, 0xcf, 0x60, 0x6d],
);

type Socket = usize;
type Handle = *mut c_void;

/// Logs `what` for `destination` the first time (no payload, ever).
fn once(what: &'static str, destination: String) {
    static SEEN: Mutex<Vec<(&str, String)>> = Mutex::new(Vec::new());
    let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
    if !seen.iter().any(|(w, d)| *w == what && *d == destination) {
        tracing::debug!(%destination, "network: {what}");
        seen.push((what, destination));
    }
}

fn wsa_error(code: i32) {
    host!("ws2_32.dll", "WSASetLastError": extern "system" fn(i32))(code);
}

fn narrow(text: *const c_char) -> Option<String> {
    (!text.is_null()).then(|| {
        // SAFETY: the title passes a NUL-terminated string.
        unsafe { CStr::from_ptr(text) }
            .to_string_lossy()
            .into_owned()
    })
}

fn wide(text: *const u16) -> Option<String> {
    // SAFETY: the title passes a NUL-terminated string or null.
    (!text.is_null()).then(|| unsafe {
        let len = (0..).take_while(|&i| *text.add(i) != 0).count();
        String::from_utf16_lossy(std::slice::from_raw_parts(text, len))
    })
}

/// An IPv4 or IPv6 `sockaddr` of `len` bytes.
fn socket_addr(addr: *const u8, len: i32) -> Option<SocketAddr> {
    let len = usize::try_from(len).ok()?;
    if addr.is_null() || len < 4 {
        return None;
    }
    // SAFETY: the title passes `len` readable bytes.
    let b = unsafe { std::slice::from_raw_parts(addr, len) };
    let port = u16::from_be_bytes([b[2], b[3]]);
    match u16::from_le_bytes([b[0], b[1]]) {
        AF_INET if len >= 16 => Some((<[u8; 4]>::try_from(&b[4..8]).ok()?, port).into()),
        AF_INET6 if len >= 28 => Some((<[u8; 16]>::try_from(&b[8..24]).ok()?, port).into()),
        _ => None,
    }
}

/// A raw address of family `kind` (`gethostbyaddr` style).
fn raw_ip(addr: *const c_char, len: i32, kind: i32) -> Option<IpAddr> {
    let len = usize::try_from(len).ok()?;
    if addr.is_null() {
        return None;
    }
    // SAFETY: the title passes `len` readable bytes.
    let b = unsafe { std::slice::from_raw_parts(addr.cast::<u8>(), len) };
    match (u16::try_from(kind).ok()?, len) {
        (AF_INET, 4..) => Some(<[u8; 4]>::try_from(&b[..4]).ok()?.into()),
        (AF_INET6, 16..) => Some(<[u8; 16]>::try_from(&b[..16]).ok()?.into()),
        _ => None,
    }
}

fn loopback(ip: IpAddr) -> bool {
    ip.to_canonical().is_loopback()
}

/// `localhost` or a loopback literal (bracketed IPv6 too).
fn loopback_name(name: &str) -> bool {
    let bare = name.trim_start_matches('[').trim_end_matches(']');
    bare.eq_ignore_ascii_case("localhost") || bare.parse().is_ok_and(loopback)
}

fn shown(addr: Option<impl ToString>) -> String {
    addr.map_or_else(|| "not an IP address".into(), |a| a.to_string())
}

/// True for a loopback `sockaddr`; otherwise logs it and sets
/// `WSAENETUNREACH`. Other address families count as off the machine.
fn reachable(what: &'static str, addr: *const u8, len: i32) -> bool {
    match socket_addr(addr, len) {
        Some(a) if loopback(a.ip()) => true,
        a => {
            once(what, shown(a));
            wsa_error(WSAENETUNREACH);
            false
        }
    }
}

/// Connecting by name: only to loopback. A name would need a lookup
/// (`WSAHOST_NOT_FOUND`), an address a route (`WSAENETUNREACH`).
fn reachable_name(name: Option<String>) -> bool {
    match name {
        Some(name) if !loopback_name(&name) => {
            let literal = name.parse::<IpAddr>().is_ok();
            once("connect blocked", name);
            wsa_error(if literal {
                WSAENETUNREACH
            } else {
                WSAHOST_NOT_FOUND
            });
            false
        }
        // No name: the host rejects the call itself.
        _ => true,
    }
}

/// Names answered without asking the network: none, `localhost`, IP
/// literals (connecting to one is vetted separately).
fn resolvable(name: Option<String>) -> bool {
    match name {
        Some(name)
            if !(name.is_empty()
                || name.eq_ignore_ascii_case("localhost")
                || name.parse::<IpAddr>().is_ok()) =>
        {
            once("name lookup blocked", name);
            wsa_error(WSAHOST_NOT_FOUND);
            false
        }
        _ => true,
    }
}

/// Reverse lookups ask DNS unless the address is loopback.
fn reverse_resolvable(ip: Option<IpAddr>) -> bool {
    match ip {
        Some(ip) if loopback(ip) => true,
        ip => {
            once("reverse lookup blocked", shown(ip));
            false
        }
    }
}

/// `getnameinfo` flags that keep a host name lookup on the machine: the
/// numeric form, as without a network, or `None` if a name is required.
fn name_info_flags(sa: *const u8, len: i32, host_wanted: bool, flags: i32) -> Option<i32> {
    if !host_wanted
        || flags & NI_NUMERICHOST != 0
        || reverse_resolvable(socket_addr(sa, len).map(|a| a.ip()))
    {
        Some(flags)
    } else if flags & NI_NAMEREQD != 0 {
        wsa_error(WSAHOST_NOT_FOUND);
        None
    } else {
        Some(flags | NI_NUMERICHOST)
    }
}

// Connects.

pub extern "system" fn connect(s: Socket, name: *const u8, len: i32) -> i32 {
    if !reachable("connect blocked", name, len) {
        return SOCKET_ERROR;
    }
    host!("ws2_32.dll", "connect": extern "system" fn(Socket, *const u8, i32) -> i32)(s, name, len)
}

pub extern "system" fn WSAConnect(
    s: Socket,
    name: *const u8,
    len: i32,
    caller_data: *const c_void,
    callee_data: *mut c_void,
    sqos: *const c_void,
    gqos: *const c_void,
) -> i32 {
    if !reachable("connect blocked", name, len) {
        return SOCKET_ERROR;
    }
    host!("ws2_32.dll", "WSAConnect": extern "system" fn(Socket, *const u8, i32, *const c_void, *mut c_void, *const c_void, *const c_void) -> i32)(
        s,
        name,
        len,
        caller_data,
        callee_data,
        sqos,
        gqos,
    )
}

pub extern "system" fn WSAConnectByNameA(
    s: Socket,
    node: *const c_char,
    service: *const c_char,
    local_len: *mut u32,
    local: *mut c_void,
    remote_len: *mut u32,
    remote: *mut c_void,
    timeout: *const c_void,
    reserved: *mut c_void,
) -> i32 {
    if !reachable_name(narrow(node)) {
        return 0;
    }
    host!("ws2_32.dll", "WSAConnectByNameA": extern "system" fn(Socket, *const c_char, *const c_char, *mut u32, *mut c_void, *mut u32, *mut c_void, *const c_void, *mut c_void) -> i32)(
        s, node, service, local_len, local, remote_len, remote, timeout, reserved,
    )
}

pub extern "system" fn WSAConnectByNameW(
    s: Socket,
    node: *const u16,
    service: *const u16,
    local_len: *mut u32,
    local: *mut c_void,
    remote_len: *mut u32,
    remote: *mut c_void,
    timeout: *const c_void,
    reserved: *mut c_void,
) -> i32 {
    if !reachable_name(wide(node)) {
        return 0;
    }
    host!("ws2_32.dll", "WSAConnectByNameW": extern "system" fn(Socket, *const u16, *const u16, *mut u32, *mut c_void, *mut u32, *mut c_void, *const c_void, *mut c_void) -> i32)(
        s, node, service, local_len, local, remote_len, remote, timeout, reserved,
    )
}

/// `SOCKET_ADDRESS`; a `SOCKET_ADDRESS_LIST` is an `i32` count, then these
/// (pointer aligned).
#[repr(C)]
struct SocketAddress {
    addr: *const u8,
    len: i32,
}

/// Every candidate must be loopback.
pub extern "system" fn WSAConnectByList(
    s: Socket,
    list: *const u8,
    local_len: *mut u32,
    local: *mut c_void,
    remote_len: *mut u32,
    remote: *mut c_void,
    timeout: *const c_void,
    reserved: *mut c_void,
) -> i32 {
    if !list.is_null() {
        // SAFETY: the title passes a `SOCKET_ADDRESS_LIST`.
        let entries = unsafe {
            let count = usize::try_from(list.cast::<i32>().read()).unwrap_or(0);
            std::slice::from_raw_parts(list.add(8).cast::<SocketAddress>(), count)
        };
        if !entries
            .iter()
            .all(|e| reachable("connect blocked", e.addr, e.len))
        {
            return 0;
        }
    }
    host!("ws2_32.dll", "WSAConnectByList": extern "system" fn(Socket, *const u8, *mut u32, *mut c_void, *mut u32, *mut c_void, *const c_void, *mut c_void) -> i32)(
        s, list, local_len, local, remote_len, remote, timeout, reserved,
    )
}

pub extern "system" fn WSAJoinLeaf(
    s: Socket,
    name: *const u8,
    len: i32,
    caller_data: *const c_void,
    callee_data: *mut c_void,
    sqos: *const c_void,
    gqos: *const c_void,
    flags: u32,
) -> Socket {
    if !reachable("connect blocked", name, len) {
        return INVALID_SOCKET;
    }
    host!("ws2_32.dll", "WSAJoinLeaf": extern "system" fn(Socket, *const u8, i32, *const c_void, *mut c_void, *const c_void, *const c_void, u32) -> Socket)(
        s,
        name,
        len,
        caller_data,
        callee_data,
        sqos,
        gqos,
        flags,
    )
}

/// `ConnectEx` as `WSAIoctl` hands it out: vetted, then the socket's own.
extern "system" fn connect_ex(
    s: Socket,
    name: *const u8,
    len: i32,
    send: *const c_void,
    send_len: u32,
    sent: *mut u32,
    overlapped: *mut c_void,
) -> i32 {
    if !reachable("connect blocked", name, len) {
        return 0;
    }
    let (mut real, mut size) = (0usize, 0u32);
    let ioctl = host!("ws2_32.dll", "WSAIoctl": extern "system" fn(Socket, u32, *const c_void, u32, *mut c_void, u32, *mut u32, *mut c_void, *const c_void) -> i32);
    let guid = WSAID_CONNECTEX;
    let found = ioctl(
        s,
        SIO_GET_EXTENSION_FUNCTION_POINTER,
        (&raw const guid).cast(),
        16,
        (&raw mut real).cast(),
        8,
        &mut size,
        std::ptr::null_mut(),
        std::ptr::null(),
    );
    if found != 0 || real == 0 {
        return 0;
    }
    // SAFETY: the provider's `ConnectEx` for this socket.
    let real = unsafe {
        std::mem::transmute::<
            usize,
            extern "system" fn(
                Socket,
                *const u8,
                i32,
                *const c_void,
                u32,
                *mut u32,
                *mut c_void,
            ) -> i32,
        >(real)
    };
    real(s, name, len, send, send_len, sent, overlapped)
}

/// The `ConnectEx` and `WSASendMsg` pointers it hands out are ours; the
/// multi-pointer query (Registered I/O, whose `RIOSendEx` takes any
/// address) is refused as by an old system. Other controls pass through.
pub extern "system" fn WSAIoctl(
    s: Socket,
    code: u32,
    input: *const c_void,
    input_len: u32,
    output: *mut c_void,
    output_len: u32,
    returned: *mut u32,
    overlapped: *mut c_void,
    completion: *const c_void,
) -> i32 {
    if code == SIO_GET_MULTIPLE_EXTENSION_FUNCTION_POINTER {
        wsa_error(WSAEINVAL);
        return SOCKET_ERROR;
    }
    let result = host!("ws2_32.dll", "WSAIoctl": extern "system" fn(Socket, u32, *const c_void, u32, *mut c_void, u32, *mut u32, *mut c_void, *const c_void) -> i32)(
        s, code, input, input_len, output, output_len, returned, overlapped, completion,
    );
    if result == 0 && code == SIO_GET_EXTENSION_FUNCTION_POINTER && input_len >= 16 {
        // SAFETY: the host just read a GUID from `input` and wrote a pointer to `output`.
        unsafe {
            let ours = match input.cast::<Guid>().read_unaligned() {
                WSAID_CONNECTEX => connect_ex as *const () as usize,
                WSAID_WSASENDMSG => WSASendMsg as *const () as usize,
                _ => return result,
            };
            output.cast::<usize>().write_unaligned(ours);
        }
    }
    result
}

// Datagram sends.

/// Without an address it sends to the connected peer, which `connect` vetted;
/// so does a stream socket whatever `to` says (Winsock ignores it there).
pub extern "system" fn sendto(
    s: Socket,
    buf: *const u8,
    len: i32,
    flags: i32,
    to: *const u8,
    to_len: i32,
) -> i32 {
    if !to.is_null() && !stream(s) && !reachable("datagram blocked", to, to_len) {
        return SOCKET_ERROR;
    }
    host!("ws2_32.dll", "sendto": extern "system" fn(Socket, *const u8, i32, i32, *const u8, i32) -> i32)(
        s, buf, len, flags, to, to_len,
    )
}

pub extern "system" fn WSASendTo(
    s: Socket,
    buffers: *const c_void,
    count: u32,
    sent: *mut u32,
    flags: u32,
    to: *const u8,
    to_len: i32,
    overlapped: *mut c_void,
    completion: *const c_void,
) -> i32 {
    if !to.is_null() && !stream(s) && !reachable("datagram blocked", to, to_len) {
        return SOCKET_ERROR;
    }
    host!("ws2_32.dll", "WSASendTo": extern "system" fn(Socket, *const c_void, u32, *mut u32, u32, *const u8, i32, *mut c_void, *const c_void) -> i32)(
        s, buffers, count, sent, flags, to, to_len, overlapped, completion,
    )
}

/// A connection-oriented socket, whose sends go to the peer `connect` vetted.
fn stream(s: Socket) -> bool {
    const SOL_SOCKET: i32 = 0xffff;
    const SO_TYPE: i32 = 0x1008;
    const SOCK_STREAM: i32 = 1;
    let (mut kind, mut len) = (0i32, 4i32);
    let getsockopt = host!("ws2_32.dll", "getsockopt": extern "system" fn(Socket, i32, i32, *mut i32, *mut i32) -> i32);
    getsockopt(s, SOL_SOCKET, SO_TYPE, &mut kind, &mut len) == 0 && kind == SOCK_STREAM
}

/// The start of a `WSAMSG`: the destination.
#[repr(C)]
struct MessageName {
    name: *const u8,
    len: i32,
}

pub extern "system" fn WSASendMsg(
    s: Socket,
    message: *const c_void,
    flags: u32,
    sent: *mut u32,
    overlapped: *mut c_void,
    completion: *const c_void,
) -> i32 {
    // SAFETY: the title passes a `WSAMSG` or null.
    if let Some(m) = unsafe { message.cast::<MessageName>().as_ref() }
        && !m.name.is_null()
        && !reachable("datagram blocked", m.name, m.len)
    {
        return SOCKET_ERROR;
    }
    host!("ws2_32.dll", "WSASendMsg": extern "system" fn(Socket, *const c_void, u32, *mut u32, *mut c_void, *const c_void) -> i32)(
        s, message, flags, sent, overlapped, completion,
    )
}

/// All interfaces become loopback, the only one an unplugged console has;
/// any other address is not ours (`WSAEADDRNOTAVAIL`).
// shortcut: `[::]` becomes `[::1]`, so a dual-stack listener no longer hears
// 127.0.0.1; bind both families if a title relies on that.
pub extern "system" fn bind(s: Socket, name: *const u8, len: i32) -> i32 {
    let host_bind = host!("ws2_32.dll", "bind": extern "system" fn(Socket, *const u8, i32) -> i32);
    match socket_addr(name, len) {
        Some(a) if loopback(a.ip()) => host_bind(s, name, len),
        Some(a) if a.ip().is_unspecified() => {
            once("bind narrowed to loopback", a.to_string());
            // SAFETY: `socket_addr` checked `len` readable bytes.
            let mut local = unsafe { std::slice::from_raw_parts(name, len as usize) }.to_vec();
            match a {
                SocketAddr::V4(_) => local[4..8].copy_from_slice(&[127, 0, 0, 1]),
                SocketAddr::V6(_) => local[23] = 1,
            }
            host_bind(s, local.as_ptr(), len)
        }
        a => {
            once("bind blocked", shown(a));
            wsa_error(WSAEADDRNOTAVAIL);
            SOCKET_ERROR
        }
    }
}

// Forward lookups.

pub extern "system" fn getaddrinfo(
    node: *const c_char,
    service: *const c_char,
    hints: *const c_void,
    result: *mut *mut c_void,
) -> i32 {
    if !resolvable(narrow(node)) {
        return WSAHOST_NOT_FOUND;
    }
    host!("ws2_32.dll", "getaddrinfo": extern "system" fn(*const c_char, *const c_char, *const c_void, *mut *mut c_void) -> i32)(
        node, service, hints, result,
    )
}

pub extern "system" fn GetAddrInfoW(
    node: *const u16,
    service: *const u16,
    hints: *const c_void,
    result: *mut *mut c_void,
) -> i32 {
    if !resolvable(wide(node)) {
        return WSAHOST_NOT_FOUND;
    }
    host!("ws2_32.dll", "GetAddrInfoW": extern "system" fn(*const u16, *const u16, *const c_void, *mut *mut c_void) -> i32)(
        node, service, hints, result,
    )
}

pub extern "system" fn GetAddrInfoExA(
    name: *const c_char,
    service: *const c_char,
    namespace: u32,
    provider: *const c_void,
    hints: *const c_void,
    result: *mut *mut c_void,
    timeout: *const c_void,
    overlapped: *mut c_void,
    completion: *const c_void,
    handle: *mut Handle,
) -> i32 {
    if !resolvable(narrow(name)) {
        return WSAHOST_NOT_FOUND;
    }
    host!("ws2_32.dll", "GetAddrInfoExA": extern "system" fn(*const c_char, *const c_char, u32, *const c_void, *const c_void, *mut *mut c_void, *const c_void, *mut c_void, *const c_void, *mut Handle) -> i32)(
        name, service, namespace, provider, hints, result, timeout, overlapped, completion, handle,
    )
}

pub extern "system" fn GetAddrInfoExW(
    name: *const u16,
    service: *const u16,
    namespace: u32,
    provider: *const c_void,
    hints: *const c_void,
    result: *mut *mut c_void,
    timeout: *const c_void,
    overlapped: *mut c_void,
    completion: *const c_void,
    handle: *mut Handle,
) -> i32 {
    if !resolvable(wide(name)) {
        return WSAHOST_NOT_FOUND;
    }
    host!("ws2_32.dll", "GetAddrInfoExW": extern "system" fn(*const u16, *const u16, u32, *const c_void, *const c_void, *mut *mut c_void, *const c_void, *mut c_void, *const c_void, *mut Handle) -> i32)(
        name, service, namespace, provider, hints, result, timeout, overlapped, completion, handle,
    )
}

pub extern "system" fn gethostbyname(name: *const c_char) -> *mut c_void {
    if !resolvable(narrow(name)) {
        return std::ptr::null_mut();
    }
    host!("ws2_32.dll", "gethostbyname": extern "system" fn(*const c_char) -> *mut c_void)(name)
}

pub extern "system" fn WSAAsyncGetHostByName(
    window: Handle,
    message: u32,
    name: *const c_char,
    buf: *mut c_char,
    buf_len: i32,
) -> Handle {
    if !resolvable(narrow(name)) {
        return std::ptr::null_mut();
    }
    host!("ws2_32.dll", "WSAAsyncGetHostByName": extern "system" fn(Handle, u32, *const c_char, *mut c_char, i32) -> Handle)(
        window, message, name, buf, buf_len,
    )
}

/// Name-space queries (DNS, also network lists and Bluetooth) are refused
/// as a console without a network answers them.
// shortcut: local name spaces are refused too; pass those through if a title
// needs one.
pub extern "system" fn WSALookupServiceBeginA(
    _restrictions: *const c_void,
    _flags: u32,
    _lookup: *mut Handle,
) -> i32 {
    once("name-space query blocked", "any".into());
    wsa_error(WSASERVICE_NOT_FOUND);
    SOCKET_ERROR
}

/// See [`WSALookupServiceBeginA`].
pub extern "system" fn WSALookupServiceBeginW(
    restrictions: *const c_void,
    flags: u32,
    lookup: *mut Handle,
) -> i32 {
    WSALookupServiceBeginA(restrictions, flags, lookup)
}

// Reverse lookups.

pub extern "system" fn gethostbyaddr(addr: *const c_char, len: i32, kind: i32) -> *mut c_void {
    if !reverse_resolvable(raw_ip(addr, len, kind)) {
        wsa_error(WSAHOST_NOT_FOUND);
        return std::ptr::null_mut();
    }
    host!("ws2_32.dll", "gethostbyaddr": extern "system" fn(*const c_char, i32, i32) -> *mut c_void)(
        addr, len, kind,
    )
}

pub extern "system" fn WSAAsyncGetHostByAddr(
    window: Handle,
    message: u32,
    addr: *const c_char,
    len: i32,
    kind: i32,
    buf: *mut c_char,
    buf_len: i32,
) -> Handle {
    if !reverse_resolvable(raw_ip(addr, len, kind)) {
        wsa_error(WSAHOST_NOT_FOUND);
        return std::ptr::null_mut();
    }
    host!("ws2_32.dll", "WSAAsyncGetHostByAddr": extern "system" fn(Handle, u32, *const c_char, i32, i32, *mut c_char, i32) -> Handle)(
        window, message, addr, len, kind, buf, buf_len,
    )
}

pub extern "system" fn getnameinfo(
    sa: *const u8,
    sa_len: i32,
    host: *mut c_char,
    host_len: u32,
    serv: *mut c_char,
    serv_len: u32,
    flags: i32,
) -> i32 {
    let Some(flags) = name_info_flags(sa, sa_len, !host.is_null(), flags) else {
        return WSAHOST_NOT_FOUND;
    };
    host!("ws2_32.dll", "getnameinfo": extern "system" fn(*const u8, i32, *mut c_char, u32, *mut c_char, u32, i32) -> i32)(
        sa, sa_len, host, host_len, serv, serv_len, flags,
    )
}

pub extern "system" fn GetNameInfoW(
    sa: *const u8,
    sa_len: i32,
    host: *mut u16,
    host_len: u32,
    serv: *mut u16,
    serv_len: u32,
    flags: i32,
) -> i32 {
    let Some(flags) = name_info_flags(sa, sa_len, !host.is_null(), flags) else {
        return WSAHOST_NOT_FOUND;
    };
    host!("ws2_32.dll", "GetNameInfoW": extern "system" fn(*const u8, i32, *mut u16, u32, *mut u16, u32, i32) -> i32)(
        sa, sa_len, host, host_len, serv, serv_len, flags,
    )
}

// WinHTTP (with virtual local responder for `achievements.xboxlive.com`).

type WinHttpCallback = unsafe extern "system" fn(Handle, usize, u32, *mut c_void, u32);

#[derive(Clone, Copy, Default)]
struct SessionMeta {
    async_mode: bool,
    callback: usize,
    notify: u32,
}

struct VirtualConnect {
    async_mode: bool,
    callback: usize,
    notify: u32,
    options: HashMap<u32, Vec<u8>>,
}

struct VirtualRequest {
    verb: String,
    object: String,
    async_mode: bool,
    callback: usize,
    notify: u32,
    context: usize,
    options: HashMap<u32, Vec<u8>>,
    req_body: Vec<u8>,
    total_len: usize,
    status_code: u16,
    resp_body: Vec<u8>,
    resp_pos: usize,
    dispatched: bool,
}

#[derive(Clone, Copy)]
enum WinHttpInfo {
    Empty,
    Dword(u32),
    Handle(usize),
    ReadBuf(usize, u32),
}

struct WinHttpJob {
    handle: usize,
    dispatch_request: bool,
    callback: usize,
    notify: u32,
    context: usize,
    status: u32,
    info: WinHttpInfo,
}

struct WinHttpQueue {
    jobs: VecDeque<WinHttpJob>,
    started: bool,
}

static SESSION_META: LazyLock<Mutex<HashMap<usize, SessionMeta>>> = LazyLock::new(Mutex::default);
static VIRTUAL_CONNECTS: LazyLock<Mutex<HashMap<usize, VirtualConnect>>> = LazyLock::new(Mutex::default);
static VIRTUAL_REQUESTS: LazyLock<Mutex<HashMap<usize, VirtualRequest>>> = LazyLock::new(Mutex::default);
// Odd sentinel handles that never collide with aligned WinHTTP heap pointers.
static NEXT_VIRTUAL_HTTP: AtomicUsize = AtomicUsize::new(0x7A00_0001);
static WINHTTP_QUEUE: LazyLock<(Mutex<WinHttpQueue>, Condvar)> = LazyLock::new(|| {
    (Mutex::new(WinHttpQueue { jobs: VecDeque::new(), started: false }), Condvar::new())
});

fn dispatch_virtual_request(req: &mut VirtualRequest) {
    if req.dispatched {
        return;
    }
    req.dispatched = true;
    let verb = req.verb.to_ascii_uppercase();
    let (status, body) = crate::achievements::xsapi_request(&verb, &req.req_body);
    tracing::info!(
        verb = %verb,
        object = %req.object,
        status,
        resp_bytes = body.len(),
        "achievements: virtual WinHTTP response"
    );
    req.status_code = status;
    req.resp_body = body.into_bytes();
    req.resp_pos = 0;
}

unsafe fn fire_winhttp_cb(
    handle: Handle,
    callback: usize,
    notify: u32,
    context: usize,
    status: u32,
    info: *mut c_void,
    info_len: u32,
) {
    if callback != 0 && (notify & status) != 0 {
        // SAFETY: caller-registered WinHTTP status callback.
        let cb: WinHttpCallback = unsafe { std::mem::transmute(callback) };
        unsafe { cb(handle, context, status, info, info_len) };
    }
}

unsafe fn run_winhttp_job(job: WinHttpJob) {
    if job.dispatch_request {
        let mut reqs = VIRTUAL_REQUESTS.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(req) = reqs.get_mut(&job.handle) {
            dispatch_virtual_request(req);
        }
    }
    let handle = job.handle as Handle;
    match job.info {
        WinHttpInfo::Empty => unsafe {
            fire_winhttp_cb(handle, job.callback, job.notify, job.context, job.status, std::ptr::null_mut(), 0);
        },
        WinHttpInfo::Dword(mut value) => unsafe {
            fire_winhttp_cb(
                handle,
                job.callback,
                job.notify,
                job.context,
                job.status,
                (&raw mut value).cast(),
                size_of::<u32>() as u32,
            );
        },
        WinHttpInfo::Handle(closed) => unsafe {
            let mut h = closed as Handle;
            fire_winhttp_cb(
                handle,
                job.callback,
                job.notify,
                job.context,
                job.status,
                (&raw mut h).cast(),
                size_of::<Handle>() as u32,
            );
        },
        WinHttpInfo::ReadBuf(ptr, len) => unsafe {
            fire_winhttp_cb(handle, job.callback, job.notify, job.context, job.status, ptr as *mut c_void, len);
        },
    }
}

fn winhttp_worker() {
    let (lock, cv) = &*WINHTTP_QUEUE;
    loop {
        let job = {
            let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
            while state.jobs.is_empty() {
                state = cv.wait(state).unwrap_or_else(|e| e.into_inner());
            }
            state.jobs.pop_front().unwrap()
        };
        // SAFETY: runs registered WinHTTP completion callback on a dedicated worker thread.
        unsafe { run_winhttp_job(job) };
    }
}

unsafe fn enqueue_winhttp_job(job: WinHttpJob) {
    let (lock, cv) = &*WINHTTP_QUEUE;
    let need_spawn = {
        let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
        let first = !state.started;
        state.started = true;
        state.jobs.push_back(job);
        cv.notify_one();
        first
    };
    if need_spawn
        && let Err(why) = std::thread::Builder::new().name("larp-winhttp".into()).spawn(winhttp_worker)
    {
        tracing::error!(%why, "winhttp: failed to spawn async callback worker; running inline");
        loop {
            let next = {
                let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
                let Some(next) = state.jobs.pop_front() else {
                    state.started = false;
                    break;
                };
                next
            };
            unsafe { run_winhttp_job(next) };
        }
    }
}

/// The one door to a server: requests, uploads and WebSockets all hang off
/// the handle this returns. `achievements.xboxlive.com` is answered locally.
pub extern "system" fn WinHttpConnect(
    session: Handle,
    server: *const u16,
    port: u16,
    reserved: u32,
) -> Handle {
    if let Some(name) = wide(server) {
        if name.eq_ignore_ascii_case("achievements.xboxlive.com") {
            let meta = SESSION_META
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(&(session as usize))
                .copied()
                .unwrap_or_default();
            let handle = NEXT_VIRTUAL_HTTP.fetch_add(4, Ordering::Relaxed);
            VIRTUAL_CONNECTS.lock().unwrap_or_else(|e| e.into_inner()).insert(
                handle,
                VirtualConnect {
                    async_mode: meta.async_mode,
                    callback: meta.callback,
                    notify: meta.notify,
                    options: HashMap::new(),
                },
            );
            tracing::info!(host = %name, port, "achievements: virtual WinHttpConnect opened");
            return handle as Handle;
        }
        if !loopback_name(&name) {
            once("HTTP connection blocked", format!("{name}:{port}"));
            // SAFETY: no pointers.
            unsafe { SetLastError(ERROR_WINHTTP_CANNOT_CONNECT) };
            return std::ptr::null_mut();
        }
    }
    host!("winhttp.dll", "WinHttpConnect": extern "system" fn(Handle, *const u16, u16, u32) -> Handle)(
        session, server, port, reserved,
    )
}

/// Sessions never use a proxy: only loopback is reachable, and a proxy
/// (named, or found by auto-detection) would carry it off the machine.
pub extern "system" fn WinHttpOpen(
    agent: *const u16,
    access: u32,
    _proxy: *const u16,
    _bypass: *const u16,
    flags: u32,
) -> Handle {
    if access != WINHTTP_ACCESS_TYPE_NO_PROXY {
        once("HTTP proxy ignored", format!("access type {access}"));
    }
    let handle = host!("winhttp.dll", "WinHttpOpen": extern "system" fn(*const u16, u32, *const u16, *const u16, u32) -> Handle)(
        agent,
        WINHTTP_ACCESS_TYPE_NO_PROXY,
        std::ptr::null(),
        std::ptr::null(),
        flags,
    );
    if !handle.is_null() {
        SESSION_META.lock().unwrap_or_else(|e| e.into_inner()).insert(
            handle as usize,
            SessionMeta { async_mode: (flags & WINHTTP_FLAG_ASYNC) != 0, callback: 0, notify: 0 },
        );
    }
    handle
}

pub extern "system" fn WinHttpOpenRequest(
    connect: Handle,
    verb: *const u16,
    object: *const u16,
    version: *const u16,
    referrer: *const u16,
    types: *const *const u16,
    flags: u32,
) -> Handle {
    if let Some((async_mode, callback, notify)) = VIRTUAL_CONNECTS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&(connect as usize))
        .map(|c| (c.async_mode, c.callback, c.notify))
    {
        let verb_str = wide(verb).unwrap_or_else(|| "GET".to_owned());
        let object_str = wide(object).unwrap_or_else(|| "/".to_owned());
        let handle = NEXT_VIRTUAL_HTTP.fetch_add(4, Ordering::Relaxed);
        VIRTUAL_REQUESTS.lock().unwrap_or_else(|e| e.into_inner()).insert(
            handle,
            VirtualRequest {
                verb: verb_str,
                object: object_str,
                async_mode,
                callback,
                notify,
                context: 0,
                options: HashMap::new(),
                req_body: Vec::new(),
                total_len: 0,
                status_code: 200,
                resp_body: Vec::new(),
                resp_pos: 0,
                dispatched: false,
            },
        );
        return handle as Handle;
    }
    host!("winhttp.dll", "WinHttpOpenRequest": extern "system" fn(Handle, *const u16, *const u16, *const u16, *const u16, *const *const u16, u32) -> Handle)(
        connect, verb, object, version, referrer, types, flags,
    )
}

pub extern "system" fn WinHttpAddRequestHeaders(
    request: Handle,
    headers: *const u16,
    len: u32,
    modifiers: u32,
) -> i32 {
    if VIRTUAL_REQUESTS.lock().unwrap_or_else(|e| e.into_inner()).contains_key(&(request as usize)) {
        return 1;
    }
    host!("winhttp.dll", "WinHttpAddRequestHeaders": extern "system" fn(Handle, *const u16, u32, u32) -> i32)(
        request, headers, len, modifiers,
    )
}

pub extern "system" fn WinHttpSendRequest(
    request: Handle,
    headers: *const u16,
    headers_len: u32,
    optional: *mut c_void,
    optional_len: u32,
    total_len: u32,
    context: usize,
) -> i32 {
    let virtual_job = {
        let mut reqs = VIRTUAL_REQUESTS.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(req) = reqs.get_mut(&(request as usize)) {
            if context != 0 {
                req.context = context;
            }
            req.total_len = total_len as usize;
            if !optional.is_null() && optional_len > 0 {
                // SAFETY: caller provides `optional_len` readable bytes.
                let slice = unsafe { std::slice::from_raw_parts(optional.cast::<u8>(), optional_len as usize) };
                req.req_body.extend_from_slice(slice);
            }
            let dispatch_now = req.req_body.len() >= req.total_len && !req.dispatched;
            if req.async_mode {
                Some(Some((dispatch_now, req.callback, req.notify, req.context)))
            } else {
                if dispatch_now {
                    dispatch_virtual_request(req);
                }
                Some(None)
            }
        } else {
            None
        }
    };
    if let Some(maybe_async) = virtual_job {
        if let Some((dispatch_request, callback, notify, ctx)) = maybe_async {
            // SAFETY: queued onto async worker thread.
            unsafe {
                enqueue_winhttp_job(WinHttpJob {
                    handle: request as usize,
                    dispatch_request,
                    callback,
                    notify,
                    context: ctx,
                    status: WINHTTP_CALLBACK_STATUS_SENDREQUEST_COMPLETE,
                    info: WinHttpInfo::Empty,
                });
            }
        }
        return 1;
    }
    host!("winhttp.dll", "WinHttpSendRequest": extern "system" fn(Handle, *const u16, u32, *mut c_void, u32, u32, usize) -> i32)(
        request, headers, headers_len, optional, optional_len, total_len, context,
    )
}

pub extern "system" fn WinHttpWriteData(
    request: Handle,
    buf: *const c_void,
    to_write: u32,
    written: *mut u32,
) -> i32 {
    let virtual_job = {
        let mut reqs = VIRTUAL_REQUESTS.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(req) = reqs.get_mut(&(request as usize)) {
            if !buf.is_null() && to_write > 0 {
                // SAFETY: caller provides `to_write` readable bytes.
                let slice = unsafe { std::slice::from_raw_parts(buf.cast::<u8>(), to_write as usize) };
                req.req_body.extend_from_slice(slice);
            }
            if !written.is_null() {
                // SAFETY: caller output pointer.
                unsafe { written.write(to_write) };
            }
            let dispatch_now = req.req_body.len() >= req.total_len && !req.dispatched;
            if req.async_mode {
                Some(Some((dispatch_now, req.callback, req.notify, req.context)))
            } else {
                if dispatch_now {
                    dispatch_virtual_request(req);
                }
                Some(None)
            }
        } else {
            None
        }
    };
    if let Some(maybe_async) = virtual_job {
        if let Some((dispatch_request, callback, notify, ctx)) = maybe_async {
            // SAFETY: queued onto async worker thread.
            unsafe {
                enqueue_winhttp_job(WinHttpJob {
                    handle: request as usize,
                    dispatch_request,
                    callback,
                    notify,
                    context: ctx,
                    status: WINHTTP_CALLBACK_STATUS_WRITE_COMPLETE,
                    info: WinHttpInfo::Dword(to_write),
                });
            }
        }
        return 1;
    }
    host!("winhttp.dll", "WinHttpWriteData": extern "system" fn(Handle, *const c_void, u32, *mut u32) -> i32)(
        request, buf, to_write, written,
    )
}

pub extern "system" fn WinHttpReceiveResponse(request: Handle, reserved: *mut c_void) -> i32 {
    let virtual_job = {
        let mut reqs = VIRTUAL_REQUESTS.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(req) = reqs.get_mut(&(request as usize)) {
            let dispatch_now = !req.dispatched;
            if req.async_mode {
                Some(Some((dispatch_now, req.callback, req.notify, req.context)))
            } else {
                if dispatch_now {
                    dispatch_virtual_request(req);
                }
                Some(None)
            }
        } else {
            None
        }
    };
    if let Some(maybe_async) = virtual_job {
        if let Some((dispatch_request, callback, notify, ctx)) = maybe_async {
            // SAFETY: queued onto async worker thread.
            unsafe {
                enqueue_winhttp_job(WinHttpJob {
                    handle: request as usize,
                    dispatch_request,
                    callback,
                    notify,
                    context: ctx,
                    status: WINHTTP_CALLBACK_STATUS_HEADERS_AVAILABLE,
                    info: WinHttpInfo::Empty,
                });
            }
        }
        return 1;
    }
    host!("winhttp.dll", "WinHttpReceiveResponse": extern "system" fn(Handle, *mut c_void) -> i32)(
        request, reserved,
    )
}

pub extern "system" fn WinHttpQueryHeaders(
    request: Handle,
    level: u32,
    name: *const u16,
    buf: *mut c_void,
    buf_len: *mut u32,
    index: *mut u32,
) -> i32 {
    let reqs = VIRTUAL_REQUESTS.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(req) = reqs.get(&(request as usize)) {
        if buf_len.is_null() {
            unsafe { SetLastError(ERROR_INVALID_PARAMETER) };
            return 0;
        }
        let query = level & !WINHTTP_QUERY_MODIFIER_MASK;
        let as_number = (level & WINHTTP_QUERY_FLAG_NUMBER) != 0;
        if as_number {
            let val: u32 = match query {
                WINHTTP_QUERY_STATUS_CODE => u32::from(req.status_code),
                WINHTTP_QUERY_CONTENT_LENGTH => req.resp_body.len() as u32,
                _ => {
                    unsafe { SetLastError(ERROR_WINHTTP_HEADER_NOT_FOUND) };
                    return 0;
                }
            };
            let room = unsafe { *buf_len } as usize;
            unsafe { *buf_len = size_of::<u32>() as u32 };
            if buf.is_null() || room < size_of::<u32>() {
                unsafe { SetLastError(ERROR_INSUFFICIENT_BUFFER) };
                return 0;
            }
            unsafe { buf.cast::<u32>().write(val) };
            return 1;
        }
        let text = match query {
            WINHTTP_QUERY_STATUS_CODE => req.status_code.to_string(),
            WINHTTP_QUERY_STATUS_TEXT => match req.status_code {
                200 => "OK".into(),
                304 => "Not Modified".into(),
                _ => "Bad Request".into(),
            },
            WINHTTP_QUERY_CONTENT_LENGTH => req.resp_body.len().to_string(),
            WINHTTP_QUERY_CONTENT_TYPE => "application/json; charset=utf-8".into(),
            WINHTTP_QUERY_RAW_HEADERS_CRLF => {
                let reason = match req.status_code {
                    304 => "Not Modified",
                    400.. => "Bad Request",
                    _ => "OK",
                };
                format!(
                    "HTTP/1.1 {} {reason}\r\nContent-Type: application/json; charset=utf-8\r\nContent-Length: {}\r\n\r\n",
                    req.status_code,
                    req.resp_body.len()
                )
            }
            _ => {
                unsafe { SetLastError(ERROR_WINHTTP_HEADER_NOT_FOUND) };
                return 0;
            }
        };
        let wide_chars: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
        let needed_bytes = (wide_chars.len() * 2) as u32;
        let room = unsafe { *buf_len };
        if buf.is_null() || room < needed_bytes {
            unsafe {
                *buf_len = needed_bytes;
                SetLastError(ERROR_INSUFFICIENT_BUFFER);
            }
            return 0;
        }
        unsafe {
            std::ptr::copy_nonoverlapping(wide_chars.as_ptr(), buf.cast::<u16>(), wide_chars.len());
            *buf_len = ((wide_chars.len() - 1) * 2) as u32;
        }
        return 1;
    }
    drop(reqs);
    host!("winhttp.dll", "WinHttpQueryHeaders": extern "system" fn(Handle, u32, *const u16, *mut c_void, *mut u32, *mut u32) -> i32)(
        request, level, name, buf, buf_len, index,
    )
}

pub extern "system" fn WinHttpQueryDataAvailable(request: Handle, available: *mut u32) -> i32 {
    let virtual_res = {
        let reqs = VIRTUAL_REQUESTS.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(req) = reqs.get(&(request as usize)) {
            let rem = req.resp_body.len().saturating_sub(req.resp_pos) as u32;
            if !available.is_null() {
                unsafe { available.write(rem) };
            }
            Some((rem, req.async_mode.then_some((req.callback, req.notify, req.context))))
        } else {
            None
        }
    };
    if let Some((rem, cb_info)) = virtual_res {
        if let Some((callback, notify, ctx)) = cb_info {
            unsafe {
                enqueue_winhttp_job(WinHttpJob {
                    handle: request as usize,
                    dispatch_request: false,
                    callback,
                    notify,
                    context: ctx,
                    status: WINHTTP_CALLBACK_STATUS_DATA_AVAILABLE,
                    info: WinHttpInfo::Dword(rem),
                });
            }
        }
        return 1;
    }
    host!("winhttp.dll", "WinHttpQueryDataAvailable": extern "system" fn(Handle, *mut u32) -> i32)(
        request, available,
    )
}

pub extern "system" fn WinHttpReadData(
    request: Handle,
    buf: *mut c_void,
    to_read: u32,
    read: *mut u32,
) -> i32 {
    let virtual_res = {
        let mut reqs = VIRTUAL_REQUESTS.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(req) = reqs.get_mut(&(request as usize)) {
            let rem = req.resp_body.len().saturating_sub(req.resp_pos);
            let n = (to_read as usize).min(rem);
            if n > 0 && !buf.is_null() {
                unsafe {
                    std::ptr::copy_nonoverlapping(req.resp_body[req.resp_pos..].as_ptr(), buf.cast::<u8>(), n);
                }
                req.resp_pos += n;
            }
            if !read.is_null() {
                unsafe { read.write(n as u32) };
            }
            Some((n as u32, req.async_mode.then_some((req.callback, req.notify, req.context))))
        } else {
            None
        }
    };
    if let Some((copied, cb_info)) = virtual_res {
        if let Some((callback, notify, ctx)) = cb_info {
            unsafe {
                enqueue_winhttp_job(WinHttpJob {
                    handle: request as usize,
                    dispatch_request: false,
                    callback,
                    notify,
                    context: ctx,
                    status: WINHTTP_CALLBACK_STATUS_READ_COMPLETE,
                    info: WinHttpInfo::ReadBuf(buf as usize, copied),
                });
            }
        }
        return 1;
    }
    host!("winhttp.dll", "WinHttpReadData": extern "system" fn(Handle, *mut c_void, u32, *mut u32) -> i32)(
        request, buf, to_read, read,
    )
}

pub extern "system" fn WinHttpSetStatusCallback(
    handle: Handle,
    callback: *const c_void,
    flags: u32,
    reserved: usize,
) -> *const c_void {
    let key = handle as usize;
    let cb_addr = callback as usize;
    if let Some(req) = VIRTUAL_REQUESTS.lock().unwrap_or_else(|e| e.into_inner()).get_mut(&key) {
        let prev = req.callback;
        req.callback = cb_addr;
        req.notify = flags;
        return prev as *const c_void;
    }
    if let Some(conn) = VIRTUAL_CONNECTS.lock().unwrap_or_else(|e| e.into_inner()).get_mut(&key) {
        let prev = conn.callback;
        conn.callback = cb_addr;
        conn.notify = flags;
        return prev as *const c_void;
    }
    if let Some(meta) = SESSION_META.lock().unwrap_or_else(|e| e.into_inner()).get_mut(&key) {
        meta.callback = cb_addr;
        meta.notify = flags;
    }
    host!("winhttp.dll", "WinHttpSetStatusCallback": extern "system" fn(Handle, *const c_void, u32, usize) -> *const c_void)(
        handle, callback, flags, reserved,
    )
}

pub extern "system" fn WinHttpSetTimeouts(
    handle: Handle,
    resolve: i32,
    connect: i32,
    send: i32,
    receive: i32,
) -> i32 {
    let key = handle as usize;
    if VIRTUAL_CONNECTS.lock().unwrap_or_else(|e| e.into_inner()).contains_key(&key)
        || VIRTUAL_REQUESTS.lock().unwrap_or_else(|e| e.into_inner()).contains_key(&key)
    {
        return 1;
    }
    host!("winhttp.dll", "WinHttpSetTimeouts": extern "system" fn(Handle, i32, i32, i32, i32) -> i32)(
        handle, resolve, connect, send, receive,
    )
}

pub extern "system" fn WinHttpQueryOption(
    handle: Handle,
    option: u32,
    buf: *mut c_void,
    buf_len: *mut u32,
) -> i32 {
    let key = handle as usize;
    let opt_val = VIRTUAL_REQUESTS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&key)
        .and_then(|r| r.options.get(&option).cloned())
        .or_else(|| {
            VIRTUAL_CONNECTS
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(&key)
                .and_then(|c| c.options.get(&option).cloned())
        });
    if let Some(value) = opt_val {
        if buf_len.is_null() {
            unsafe { SetLastError(ERROR_INVALID_PARAMETER) };
            return 0;
        }
        let room = unsafe { *buf_len } as usize;
        unsafe { *buf_len = value.len() as u32 };
        if buf.is_null() || room < value.len() {
            unsafe { SetLastError(ERROR_INSUFFICIENT_BUFFER) };
            return 0;
        }
        unsafe { std::ptr::copy_nonoverlapping(value.as_ptr(), buf.cast::<u8>(), value.len()) };
        return 1;
    }
    host!("winhttp.dll", "WinHttpQueryOption": extern "system" fn(Handle, u32, *mut c_void, *mut u32) -> i32)(
        handle, option, buf, buf_len,
    )
}

pub extern "system" fn WinHttpCloseHandle(handle: Handle) -> i32 {
    let key = handle as usize;
    let closed_virtual = if let Some(r) = VIRTUAL_REQUESTS.lock().unwrap_or_else(|e| e.into_inner()).remove(&key) {
        Some((r.async_mode, r.callback, r.notify, r.context))
    } else if let Some(c) = VIRTUAL_CONNECTS.lock().unwrap_or_else(|e| e.into_inner()).remove(&key) {
        let ctx = c
            .options
            .get(&WINHTTP_OPTION_CONTEXT_VALUE)
            .and_then(|v| v.get(..size_of::<usize>()))
            .map_or(0, |b| usize::from_le_bytes(b.try_into().unwrap_or_default()));
        Some((c.async_mode, c.callback, c.notify, ctx))
    } else {
        None
    };
    if let Some((async_mode, callback, notify, context)) = closed_virtual {
        if callback != 0 && (notify & WINHTTP_CALLBACK_STATUS_HANDLE_CLOSING) != 0 {
            if async_mode {
                unsafe {
                    enqueue_winhttp_job(WinHttpJob {
                        handle: key,
                        dispatch_request: false,
                        callback,
                        notify,
                        context,
                        status: WINHTTP_CALLBACK_STATUS_HANDLE_CLOSING,
                        info: WinHttpInfo::Handle(key),
                    });
                }
            } else {
                let mut closed = handle;
                unsafe {
                    fire_winhttp_cb(
                        handle,
                        callback,
                        notify,
                        context,
                        WINHTTP_CALLBACK_STATUS_HANDLE_CLOSING,
                        (&raw mut closed).cast(),
                        size_of::<Handle>() as u32,
                    );
                }
            }
        }
        return 1;
    }
    SESSION_META.lock().unwrap_or_else(|e| e.into_inner()).remove(&key);
    host!("winhttp.dll", "WinHttpCloseHandle": extern "system" fn(Handle) -> i32)(handle)
}

/// See [`WinHttpOpen`]: a proxy set later is accepted and not used.
pub extern "system" fn WinHttpSetOption(
    handle: Handle,
    option: u32,
    buffer: *const c_void,
    len: u32,
) -> i32 {
    if option == WINHTTP_OPTION_PROXY {
        once("HTTP proxy ignored", "WINHTTP_OPTION_PROXY".into());
        return 1;
    }
    let key = handle as usize;
    let effective_len = if option == WINHTTP_OPTION_CONTEXT_VALUE { size_of::<usize>() } else { len as usize };
    let value = if buffer.is_null() {
        Vec::new()
    } else {
        unsafe { std::slice::from_raw_parts(buffer.cast::<u8>(), effective_len) }.to_vec()
    };
    if let Some(req) = VIRTUAL_REQUESTS.lock().unwrap_or_else(|e| e.into_inner()).get_mut(&key) {
        if option == WINHTTP_OPTION_CONTEXT_VALUE && value.len() >= size_of::<usize>() {
            req.context = usize::from_le_bytes(value[..size_of::<usize>()].try_into().unwrap_or_default());
        }
        req.options.insert(option, value);
        return 1;
    }
    if let Some(conn) = VIRTUAL_CONNECTS.lock().unwrap_or_else(|e| e.into_inner()).get_mut(&key) {
        conn.options.insert(option, value);
        return 1;
    }
    host!("winhttp.dll", "WinHttpSetOption": extern "system" fn(Handle, u32, *const c_void, u32) -> i32)(
        handle, option, buffer, len,
    )
}

/// Proxy auto-detection asks the network (DHCP, DNS, a PAC download).
fn no_auto_proxy() -> u32 {
    once("HTTP proxy auto-detection blocked", "WPAD/PAC".into());
    ERROR_WINHTTP_AUTODETECTION_FAILED
}

pub extern "system" fn WinHttpDetectAutoProxyConfigUrl(_flags: u32, _url: *mut *mut u16) -> i32 {
    // SAFETY: no pointers.
    unsafe { SetLastError(no_auto_proxy()) };
    0
}

pub extern "system" fn WinHttpGetProxyForUrl(
    _session: Handle,
    _url: *const u16,
    _options: *const c_void,
    _info: *mut c_void,
) -> i32 {
    // SAFETY: no pointers.
    unsafe { SetLastError(no_auto_proxy()) };
    0
}

pub extern "system" fn WinHttpGetProxyForUrlEx(
    _resolver: Handle,
    _url: *const u16,
    _options: *const c_void,
    _context: usize,
) -> u32 {
    no_auto_proxy()
}

pub extern "system" fn WinHttpGetProxyForUrlEx2(
    _resolver: Handle,
    _url: *const u16,
    _options: *const c_void,
    _selection_len: u32,
    _selection: *const u8,
    _context: usize,
) -> u32 {
    no_auto_proxy()
}

pub extern "system" fn WinHttpGetProxySettingsEx(
    _resolver: Handle,
    _kind: i32,
    _params: *const c_void,
    _context: usize,
) -> u32 {
    no_auto_proxy()
}

/// Winsock imports by ordinal; the Winsock 1.1 numbers are fixed.
fn ordinal(name: &'static str, f: usize) -> HleExport {
    HleExport { name, address: f }
}

pub(crate) fn module() -> HleModule {
    HleModule {
        name: "net",
        dlls: &["ws2_32.dll", "winhttp.dll"],
        exports: vec![
            hle_export!(connect),
            hle_export!(WSAConnect),
            hle_export!(WSAConnectByNameA),
            hle_export!(WSAConnectByNameW),
            hle_export!(WSAConnectByList),
            hle_export!(WSAJoinLeaf),
            hle_export!(WSAIoctl),
            hle_export!(sendto),
            hle_export!(WSASendTo),
            hle_export!(WSASendMsg),
            hle_export!(bind),
            hle_export!(getaddrinfo),
            hle_export!(GetAddrInfoW),
            hle_export!(GetAddrInfoExA),
            hle_export!(GetAddrInfoExW),
            hle_export!(gethostbyname),
            hle_export!(WSAAsyncGetHostByName),
            hle_export!(WSALookupServiceBeginA),
            hle_export!(WSALookupServiceBeginW),
            hle_export!(gethostbyaddr),
            hle_export!(WSAAsyncGetHostByAddr),
            hle_export!(getnameinfo),
            hle_export!(GetNameInfoW),
            hle_export!(WinHttpConnect),
            hle_export!(WinHttpOpen),
            hle_export!(WinHttpOpenRequest),
            hle_export!(WinHttpAddRequestHeaders),
            hle_export!(WinHttpSendRequest),
            hle_export!(WinHttpWriteData),
            hle_export!(WinHttpReceiveResponse),
            hle_export!(WinHttpQueryHeaders),
            hle_export!(WinHttpQueryDataAvailable),
            hle_export!(WinHttpReadData),
            hle_export!(WinHttpSetStatusCallback),
            hle_export!(WinHttpSetTimeouts),
            hle_export!(WinHttpQueryOption),
            hle_export!(WinHttpSetOption),
            hle_export!(WinHttpCloseHandle),
            hle_export!(WinHttpDetectAutoProxyConfigUrl),
            hle_export!(WinHttpGetProxyForUrl),
            hle_export!(WinHttpGetProxyForUrlEx),
            hle_export!(WinHttpGetProxyForUrlEx2),
            hle_export!(WinHttpGetProxySettingsEx),
            ordinal("#2", bind as *const () as usize),
            ordinal("#4", connect as *const () as usize),
            ordinal("#20", sendto as *const () as usize),
            ordinal("#51", gethostbyaddr as *const () as usize),
            ordinal("#52", gethostbyname as *const () as usize),
            ordinal("#102", WSAAsyncGetHostByAddr as *const () as usize),
            ordinal("#103", WSAAsyncGetHostByName as *const () as usize),
        ],
    }
}
