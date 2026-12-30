//! Native macOS Bonjour (`<dns_sd.h>` / system `mDNSResponder`) discovery backend for Ferry.
//! Replaces `mdns-sd`'s self-bound UDP 5353 socket on macOS so rustyfiles shares the OS responder
//! cleanly with zero third-party dependencies.

use std::collections::HashMap;
use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use crate::discovery::{Seen, parse_link};
use crate::Inner;

/// Service type passed to `DNSServiceRegister` / `DNSServiceBrowse` (no trailing `.local.`).
const REGTYPE: &str = "_rustyfiles._udp";

const K_DNS_SERVICE_ERR_NO_ERROR: i32 = 0;
const K_DNS_SERVICE_FLAGS_MORE_COMING: u32 = 0x1;
const K_DNS_SERVICE_FLAGS_ADD: u32 = 0x2;
const K_DNS_SERVICE_PROTOCOL_IPV4: u32 = 0x01;
const K_DNS_SERVICE_PROTOCOL_IPV6: u32 = 0x02;

const POLLIN: i16 = 0x0001;

type DnsServiceRef = *mut c_void;
type DnsServiceErrorType = i32;

#[repr(C)]
struct PollFd {
    fd: c_int,
    events: i16,
    revents: i16,
}

#[repr(C)]
struct SockAddr {
    sa_len: u8,
    sa_family: u8,
    sa_data: [u8; 14],
}

#[repr(C)]
struct SockAddrIn {
    sin_len: u8,
    sin_family: u8,
    sin_port: u16,
    sin_addr: [u8; 4],
    sin_zero: [u8; 8],
}

#[repr(C)]
struct SockAddrIn6 {
    sin6_len: u8,
    sin6_family: u8,
    sin6_port: u16,
    sin6_flowinfo: u32,
    sin6_addr: [u8; 16],
    sin6_scope_id: u32,
}

const AF_INET: u8 = 2;
const AF_INET6: u8 = 30;

type RegisterReply = extern "C" fn(
    sd_ref: DnsServiceRef,
    flags: u32,
    error_code: DnsServiceErrorType,
    name: *const c_char,
    regtype: *const c_char,
    domain: *const c_char,
    context: *mut c_void,
);

type BrowseReply = extern "C" fn(
    sd_ref: DnsServiceRef,
    flags: u32,
    interface_index: u32,
    error_code: DnsServiceErrorType,
    service_name: *const c_char,
    regtype: *const c_char,
    reply_domain: *const c_char,
    context: *mut c_void,
);

type ResolveReply = extern "C" fn(
    sd_ref: DnsServiceRef,
    flags: u32,
    interface_index: u32,
    error_code: DnsServiceErrorType,
    fullname: *const c_char,
    hosttarget: *const c_char,
    port: u16,
    txt_len: u16,
    txt_record: *const u8,
    context: *mut c_void,
);

type GetAddrInfoReply = extern "C" fn(
    sd_ref: DnsServiceRef,
    flags: u32,
    interface_index: u32,
    error_code: DnsServiceErrorType,
    hostname: *const c_char,
    address: *const SockAddr,
    ttl: u32,
    context: *mut c_void,
);

// SAFETY: System `<dns_sd.h>` symbols live in libSystem on macOS.
unsafe extern "C" {
    fn poll(fds: *mut PollFd, nfds: u32, timeout: c_int) -> c_int;
    fn DNSServiceRefSockFD(sd_ref: DnsServiceRef) -> c_int;
    fn DNSServiceProcessResult(sd_ref: DnsServiceRef) -> DnsServiceErrorType;
    fn DNSServiceRefDeallocate(sd_ref: DnsServiceRef);

    fn DNSServiceRegister(
        sd_ref: *mut DnsServiceRef,
        flags: u32,
        interface_index: u32,
        name: *const c_char,
        regtype: *const c_char,
        domain: *const c_char,
        host: *const c_char,
        port: u16,
        txt_len: u16,
        txt_record: *const c_void,
        callback: Option<RegisterReply>,
        context: *mut c_void,
    ) -> DnsServiceErrorType;

    fn DNSServiceUpdateRecord(
        sd_ref: DnsServiceRef,
        record_ref: *mut c_void,
        flags: u32,
        rdlen: u16,
        rdata: *const c_void,
        ttl: u32,
    ) -> DnsServiceErrorType;

    fn DNSServiceBrowse(
        sd_ref: *mut DnsServiceRef,
        flags: u32,
        interface_index: u32,
        regtype: *const c_char,
        domain: *const c_char,
        callback: Option<BrowseReply>,
        context: *mut c_void,
    ) -> DnsServiceErrorType;

    fn DNSServiceResolve(
        sd_ref: *mut DnsServiceRef,
        flags: u32,
        interface_index: u32,
        name: *const c_char,
        regtype: *const c_char,
        domain: *const c_char,
        callback: Option<ResolveReply>,
        context: *mut c_void,
    ) -> DnsServiceErrorType;

    fn DNSServiceGetAddrInfo(
        sd_ref: *mut DnsServiceRef,
        flags: u32,
        interface_index: u32,
        protocol: u32,
        hostname: *const c_char,
        callback: Option<GetAddrInfoReply>,
        context: *mut c_void,
    ) -> DnsServiceErrorType;
}

struct ServiceRefGuard(DnsServiceRef);

// SAFETY: `DNSServiceRef` is an opaque handle to a libSystem mDNSResponder IPC socket;
// we only deallocate it once on drop and never call into it concurrently without a Mutex.
unsafe impl Send for ServiceRefGuard {}

impl Drop for ServiceRefGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: Handle was returned by a successful `DNSService*` call.
            unsafe { DNSServiceRefDeallocate(self.0) };
        }
    }
}

fn build_txt_wire(pairs: &[(&str, &str)]) -> Vec<u8> {
    let mut wire = Vec::new();
    for (k, v) in pairs {
        let entry_len = k.len() + 1 + v.len();
        if entry_len > u8::MAX as usize {
            continue;
        }
        wire.push(entry_len as u8);
        wire.extend_from_slice(k.as_bytes());
        wire.push(b'=');
        wire.extend_from_slice(v.as_bytes());
    }
    wire
}

fn parse_txt_wire(txt: &[u8]) -> HashMap<String, String> {
    let mut map = HashMap::new();
    let mut i = 0;
    while i < txt.len() {
        let len = txt[i] as usize;
        i += 1;
        if len == 0 || i + len > txt.len() {
            break;
        }
        if let Ok(entry) = std::str::from_utf8(&txt[i..i + len]) {
            if let Some((k, v)) = entry.split_once('=') {
                map.insert(k.to_string(), v.to_string());
            }
        }
        i += len;
    }
    map
}

fn pump_until(sd_ref: DnsServiceRef, timeout: Duration, done: &dyn Fn() -> bool) {
    // SAFETY: `sd_ref` is a valid active service reference.
    let fd = unsafe { DNSServiceRefSockFD(sd_ref) };
    if fd < 0 {
        return;
    }
    let deadline = Instant::now() + timeout;
    while !done() {
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else { break };
        let ms = remaining.as_millis().clamp(1, 200) as c_int;
        let mut pfd = PollFd { fd, events: POLLIN, revents: 0 };
        // SAFETY: `pfd` points to one valid `PollFd`.
        let rc = unsafe { poll(&raw mut pfd, 1, ms) };
        if rc > 0 && (pfd.revents & POLLIN != 0) {
            // SAFETY: `sd_ref` has readable event data from mDNSResponder.
            if unsafe { DNSServiceProcessResult(sd_ref) } != K_DNS_SERVICE_ERR_NO_ERROR {
                break;
            }
        } else if rc < 0 {
            break;
        }
    }
}

struct RegisterState {
    done: bool,
    ok: bool,
}

extern "C" fn register_cb(
    _sd_ref: DnsServiceRef,
    _flags: u32,
    error_code: DnsServiceErrorType,
    _name: *const c_char,
    _regtype: *const c_char,
    _domain: *const c_char,
    context: *mut c_void,
) {
    // SAFETY: `context` points to a live `RegisterState` owned by `advertise()`.
    let state = unsafe { &mut *context.cast::<RegisterState>() };
    state.done = true;
    state.ok = error_code == K_DNS_SERVICE_ERR_NO_ERROR;
}

struct ResolveState {
    done: bool,
    hosttarget: Option<String>,
    port: u16,
    txt: HashMap<String, String>,
}

extern "C" fn resolve_cb(
    _sd_ref: DnsServiceRef,
    _flags: u32,
    _interface_index: u32,
    error_code: DnsServiceErrorType,
    _fullname: *const c_char,
    hosttarget: *const c_char,
    port: u16,
    txt_len: u16,
    txt_record: *const u8,
    context: *mut c_void,
) {
    // SAFETY: `context` points to a live `ResolveState` owned by `resolve_service()`.
    let state = unsafe { &mut *context.cast::<ResolveState>() };
    state.done = true;
    if error_code != K_DNS_SERVICE_ERR_NO_ERROR || hosttarget.is_null() {
        return;
    }
    // SAFETY: `hosttarget` is NUL-terminated for the duration of the callback.
    state.hosttarget = Some(unsafe { CStr::from_ptr(hosttarget) }.to_string_lossy().into_owned());
    state.port = u16::from_be(port);
    if !txt_record.is_null() && txt_len > 0 {
        // SAFETY: `txt_record` is valid for `txt_len` bytes during the callback.
        let slice = unsafe { std::slice::from_raw_parts(txt_record, txt_len as usize) };
        state.txt = parse_txt_wire(slice);
    }
}

struct AddrState {
    addrs: Vec<IpAddr>,
    done: bool,
}

extern "C" fn addr_cb(
    _sd_ref: DnsServiceRef,
    flags: u32,
    _interface_index: u32,
    error_code: DnsServiceErrorType,
    _hostname: *const c_char,
    address: *const SockAddr,
    _ttl: u32,
    context: *mut c_void,
) {
    // SAFETY: `context` points to a live `AddrState` owned by `resolve_addrs()`.
    let state = unsafe { &mut *context.cast::<AddrState>() };
    if error_code == K_DNS_SERVICE_ERR_NO_ERROR && !address.is_null() {
        // SAFETY: `address` points to a valid sockaddr header.
        let family = unsafe { (*address).sa_family };
        if family == AF_INET && (flags & K_DNS_SERVICE_FLAGS_ADD != 0) {
            // SAFETY: `sa_family == AF_INET` guarantees `SockAddrIn` layout.
            let sin = unsafe { &*address.cast::<SockAddrIn>() };
            state.addrs.push(IpAddr::V4(Ipv4Addr::from(sin.sin_addr)));
        } else if family == AF_INET6 && (flags & K_DNS_SERVICE_FLAGS_ADD != 0) {
            // SAFETY: `sa_family == AF_INET6` guarantees `SockAddrIn6` layout.
            let sin6 = unsafe { &*address.cast::<SockAddrIn6>() };
            state.addrs.push(IpAddr::V6(Ipv6Addr::from(sin6.sin6_addr)));
        }
    }
    if flags & K_DNS_SERVICE_FLAGS_MORE_COMING == 0 {
        state.done = true;
    }
}

fn resolve_addrs(host: &str, interface_index: u32, timeout: Duration) -> Vec<IpAddr> {
    let Ok(c_host) = CString::new(host) else { return Vec::new() };
    let mut state = Box::new(AddrState { addrs: Vec::new(), done: false });
    let mut raw_ref: DnsServiceRef = std::ptr::null_mut();
    // SAFETY: Valid C string, callback, and pinned heap context.
    let err = unsafe {
        DNSServiceGetAddrInfo(
            &raw mut raw_ref,
            0,
            interface_index,
            K_DNS_SERVICE_PROTOCOL_IPV4 | K_DNS_SERVICE_PROTOCOL_IPV6,
            c_host.as_ptr(),
            Some(addr_cb),
            (&raw mut *state).cast(),
        )
    };
    if err != K_DNS_SERVICE_ERR_NO_ERROR || raw_ref.is_null() {
        return Vec::new();
    }
    let _guard = ServiceRefGuard(raw_ref);
    pump_until(raw_ref, timeout, &|| state.done);
    state.addrs
}

fn resolve_service(name: &str, regtype: &str, domain: &str, interface_index: u32) -> Option<Seen> {
    let c_name = CString::new(name).ok()?;
    let c_regtype = CString::new(regtype).ok()?;
    let c_domain = CString::new(domain).ok()?;
    let mut state = Box::new(ResolveState {
        done: false,
        hosttarget: None,
        port: 0,
        txt: HashMap::new(),
    });
    let mut raw_ref: DnsServiceRef = std::ptr::null_mut();
    // SAFETY: Valid C strings, callback, and pinned heap context.
    let err = unsafe {
        DNSServiceResolve(
            &raw mut raw_ref,
            0,
            interface_index,
            c_name.as_ptr(),
            c_regtype.as_ptr(),
            c_domain.as_ptr(),
            Some(resolve_cb),
            (&raw mut *state).cast(),
        )
    };
    if err != K_DNS_SERVICE_ERR_NO_ERROR || raw_ref.is_null() {
        return None;
    }
    let _guard = ServiceRefGuard(raw_ref);
    pump_until(raw_ref, Duration::from_secs(2), &|| state.done);
    let host = state.hosttarget?;
    let addrs = resolve_addrs(&host, interface_index, Duration::from_secs(2));
    let id = state.txt.get("id").cloned().unwrap_or_else(|| name.to_string());
    let link = state.txt.get("link").map(|l| parse_link(l)).unwrap_or_default();
    Some(Seen {
        name: state.txt.get("name").cloned().unwrap_or_else(|| id.clone()),
        os: state.txt.get("os").cloned().unwrap_or_default(),
        proto: state.txt.get("proto").and_then(|p| p.parse().ok()).unwrap_or(0),
        vis: state.txt.get("vis").cloned().unwrap_or_else(|| "everyone".into()),
        link_kind: link.0,
        link_mbps: link.1,
        addrs,
        port: state.port,
        id,
    })
}

struct BrowseCtx {
    inner: Weak<Inner>,
}

extern "C" fn browse_cb(
    _sd_ref: DnsServiceRef,
    flags: u32,
    interface_index: u32,
    error_code: DnsServiceErrorType,
    service_name: *const c_char,
    regtype: *const c_char,
    reply_domain: *const c_char,
    context: *mut c_void,
) {
    if error_code != K_DNS_SERVICE_ERR_NO_ERROR || service_name.is_null() || regtype.is_null() || reply_domain.is_null() {
        return;
    }
    // SAFETY: `context` points to a live `BrowseCtx` owned by the browse thread.
    let ctx = unsafe { &*context.cast::<BrowseCtx>() };
    let Some(inner) = ctx.inner.upgrade() else { return };
    // SAFETY: Strings are NUL-terminated for the duration of the callback.
    let name = unsafe { CStr::from_ptr(service_name) }.to_string_lossy().into_owned();
    let rtype = unsafe { CStr::from_ptr(regtype) }.to_string_lossy().into_owned();
    let domain = unsafe { CStr::from_ptr(reply_domain) }.to_string_lossy().into_owned();
    if flags & K_DNS_SERVICE_FLAGS_ADD != 0 {
        if let Some(seen) = resolve_service(&name, &rtype, &domain, interface_index) {
            inner.peer_seen(seen);
        }
    } else {
        inner.peer_gone(&name);
    }
}

fn spawn_browser(inner: Weak<Inner>) -> anyhow::Result<Arc<AtomicBool>> {
    let stop = Arc::new(AtomicBool::new(false));
    let stop_bg = stop.clone();
    std::thread::Builder::new().name("rf-nearby-bonjour".into()).spawn(move || {
        let Ok(c_regtype) = CString::new(REGTYPE) else { return };
        let mut ctx = Box::new(BrowseCtx { inner });
        let mut raw_ref: DnsServiceRef = std::ptr::null_mut();
        // SAFETY: Valid C string, callback, and pinned heap context.
        let err = unsafe {
            DNSServiceBrowse(
                &raw mut raw_ref,
                0,
                0,
                c_regtype.as_ptr(),
                std::ptr::null(),
                Some(browse_cb),
                (&raw mut *ctx).cast(),
            )
        };
        if err != K_DNS_SERVICE_ERR_NO_ERROR || raw_ref.is_null() {
            return;
        }
        let _guard = ServiceRefGuard(raw_ref);
        // SAFETY: `raw_ref` is a valid active browse reference.
        let fd = unsafe { DNSServiceRefSockFD(raw_ref) };
        if fd < 0 {
            return;
        }
        while !stop_bg.load(Ordering::Relaxed) {
            if ctx.inner.strong_count() == 0 {
                break;
            }
            let mut pfd = PollFd { fd, events: POLLIN, revents: 0 };
            // SAFETY: `pfd` points to one valid `PollFd`.
            let rc = unsafe { poll(&raw mut pfd, 1, 200) };
            if rc > 0 && (pfd.revents & POLLIN != 0) {
                // SAFETY: `raw_ref` has readable event data from mDNSResponder.
                if unsafe { DNSServiceProcessResult(raw_ref) } != K_DNS_SERVICE_ERR_NO_ERROR {
                    break;
                }
            } else if rc < 0 {
                break;
            }
        }
    })?;
    Ok(stop)
}

pub struct Discovery {
    browse_stop: Mutex<Option<Arc<AtomicBool>>>,
    registered: Mutex<Option<(ServiceRefGuard, String, u16)>>,
}

impl Discovery {
    pub fn start(inner: Weak<Inner>) -> anyhow::Result<Discovery> {
        let stop = spawn_browser(inner)?;
        Ok(Discovery {
            browse_stop: Mutex::new(Some(stop)),
            registered: Mutex::new(None),
        })
    }

    pub fn browse_again(&self, inner: Weak<Inner>) -> anyhow::Result<()> {
        let mut slot = self.browse_stop.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(prev) = slot.take() {
            prev.store(true, Ordering::Relaxed);
        }
        *slot = Some(spawn_browser(inner)?);
        Ok(())
    }

    pub fn advertise(
        &self,
        id: &str,
        name: &str,
        os: &str,
        port: u16,
        vis: Option<&str>,
        link: Option<&str>,
    ) -> anyhow::Result<()> {
        let mut reg = self.registered.lock().unwrap_or_else(|e| e.into_inner());
        let Some(vis) = vis else {
            *reg = None;
            return Ok(());
        };
        let proto = crate::proto::PROTOCOL.to_string();
        let mut pairs = vec![
            ("id", id),
            ("name", name),
            ("os", os),
            ("proto", proto.as_str()),
            ("vis", vis),
        ];
        if let Some(l) = link {
            pairs.push(("link", l));
        }
        let txt = build_txt_wire(&pairs);
        let txt_len = u16::try_from(txt.len()).map_err(|_| anyhow::anyhow!("TXT record too long"))?;

        // Update TXT record in place when id and port match (avoids goodbye grace race).
        if let Some((guard, reg_id, reg_port)) = reg.as_ref() {
            if reg_id == id && *reg_port == port {
                // SAFETY: `guard.0` is an active registered service ref and `txt` is valid for `txt_len`.
                let rc = unsafe {
                    DNSServiceUpdateRecord(guard.0, std::ptr::null_mut(), 0, txt_len, txt.as_ptr().cast(), 0)
                };
                if rc == K_DNS_SERVICE_ERR_NO_ERROR {
                    return Ok(());
                }
            }
        }

        // Otherwise register a fresh Bonjour service.
        *reg = None;
        let c_name = CString::new(id)?;
        let c_regtype = CString::new(REGTYPE)?;
        let mut state = Box::new(RegisterState { done: false, ok: false });
        let mut raw_ref: DnsServiceRef = std::ptr::null_mut();
        // SAFETY: Valid C strings, TXT buffer, callback, and pinned heap context.
        let err = unsafe {
            DNSServiceRegister(
                &raw mut raw_ref,
                0,
                0,
                c_name.as_ptr(),
                c_regtype.as_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                port.to_be(),
                txt_len,
                txt.as_ptr().cast(),
                Some(register_cb),
                (&raw mut *state).cast(),
            )
        };
        if err != K_DNS_SERVICE_ERR_NO_ERROR || raw_ref.is_null() {
            anyhow::bail!("DNSServiceRegister failed ({err})");
        }
        let guard = ServiceRefGuard(raw_ref);
        pump_until(raw_ref, Duration::from_millis(500), &|| state.done);
        if state.done && !state.ok {
            anyhow::bail!("DNSServiceRegister callback reported error");
        }
        *reg = Some((guard, id.to_string(), port));
        Ok(())
    }

    pub fn shutdown(&self) {
        if let Some(stop) = self.browse_stop.lock().unwrap_or_else(|e| e.into_inner()).take() {
            stop.store(true, Ordering::Relaxed);
        }
        *self.registered.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn txt_wire_round_trips() {
        let pairs = [("id", "abc123"), ("name", "Mac Studio"), ("vis", "everyone")];
        let wire = build_txt_wire(&pairs);
        let parsed = parse_txt_wire(&wire);
        assert_eq!(parsed.get("id").map(String::as_str), Some("abc123"));
        assert_eq!(parsed.get("name").map(String::as_str), Some("Mac Studio"));
        assert_eq!(parsed.get("vis").map(String::as_str), Some("everyone"));
    }
}
