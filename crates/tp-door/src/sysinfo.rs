//! What `sys.info` reports about this PC, the way Node's `os` module reads it (m67 §5.3; libuv
//! `uv_os_uname`, `uv_cpu_info`, `uv_interface_addresses`, `uv_get_free_memory`): Win32 on
//! Windows, libc and Mach on macOS. Blocking but quick: call it off the runtime's workers.

use std::net::Ipv4Addr;

use crate::util::js_trim;

/// The static part of `sys.info`.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct OsInfo {
    pub(crate) hostname: String,
    pub(crate) user: String,
    pub(crate) os: String,
    pub(crate) release: String,
    pub(crate) arch: &'static str,
    pub(crate) uptime_sec: u64,
    pub(crate) cpu_model: String,
    pub(crate) cpu_count: u64,
    pub(crate) mem_total: u64,
    pub(crate) mem_free: u64,
    pub(crate) ips: Vec<String>,
}

/// CPU time summed over every processor (any unit): idle and the total.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct CpuTimes {
    pub(crate) idle: u64,
    pub(crate) total: u64,
}

/// This PC now.
pub(crate) fn os_info() -> OsInfo {
    let (os, release) = imp::os_release();
    let (mem_total, mem_free) = imp::memory();
    OsInfo {
        hostname: imp::hostname(),
        user: tp_ipc::names::current_user(),
        os,
        release,
        arch: arch(),
        uptime_sec: imp::uptime_sec(),
        cpu_model: js_trim(&imp::cpu_model()).to_string(),
        cpu_count: imp::cpu_count(),
        mem_total,
        mem_free,
        ips: list_ips(&imp::addresses()),
    }
}

/// The processors' times now (`None` when the system does not say).
pub(crate) fn cpu_times() -> Option<CpuTimes> {
    imp::cpu_times()
}

/// `os.arch()`.
fn arch() -> &'static str {
    if cfg!(target_arch = "x86_64") {
        "x64"
    } else if cfg!(target_arch = "aarch64") {
        "arm64"
    } else if cfg!(target_arch = "x86") {
        "ia32"
    } else {
        std::env::consts::ARCH
    }
}

/// The load between two samples, in percent rounded to 0.1 (system.js `sampleCpuLoad`).
pub(crate) fn cpu_load(a: CpuTimes, b: CpuTimes) -> f64 {
    let total = b.total.saturating_sub(a.total);
    if total == 0 {
        return 0.0;
    }
    let idle = b.idle.saturating_sub(a.idle);
    let load = (1.0 - idle as f64 / total as f64) * 100.0;
    crate::params::js_round(load.clamp(0.0, 100.0) * 10.0) / 10.0
}

/// A Tailscale address (100.64.0.0/10).
fn is_tailscale(ip: &Ipv4Addr) -> bool {
    let [a, b, ..] = ip.octets();
    a == 100 && (64..=127).contains(&b)
}

/// system.js `listIps`: the non-internal IPv4 addresses (link-local 169.254/16 left out), each
/// once, in interface order with the Tailscale ones first.
pub(crate) fn list_ips(addrs: &[(Ipv4Addr, bool)]) -> Vec<String> {
    let mut ips: Vec<Ipv4Addr> = Vec::new();
    for (ip, internal) in addrs {
        let link_local = ip.octets()[..2] == [169, 254];
        if !internal && !link_local && !ips.contains(ip) {
            ips.push(*ip);
        }
    }
    ips.sort_by_key(|ip| !is_tailscale(ip));
    ips.iter().map(Ipv4Addr::to_string).collect()
}

// ---- Windows -----------------------------------------------------------------------------

#[cfg(windows)]
mod imp {
    use std::ffi::c_void;
    use std::net::Ipv4Addr;

    use super::CpuTimes;

    // The Win32 calls are declared here with their documented C signatures (a prefix of
    // IP_ADAPTER_ADDRESSES_LH and IP_ADAPTER_UNICAST_ADDRESS_LH is enough: they are only read).

    #[repr(C)]
    #[allow(dead_code)] // FFI layout
    struct MemoryStatusEx {
        length: u32,
        memory_load: u32,
        total_phys: u64,
        avail_phys: u64,
        total_page_file: u64,
        avail_page_file: u64,
        total_virtual: u64,
        avail_virtual: u64,
        avail_extended_virtual: u64,
    }

    #[repr(C)]
    #[allow(dead_code)] // FFI layout
    struct SystemInfo {
        processor_architecture: u16,
        reserved: u16,
        page_size: u32,
        minimum_application_address: *mut c_void,
        maximum_application_address: *mut c_void,
        active_processor_mask: usize,
        number_of_processors: u32,
        processor_type: u32,
        allocation_granularity: u32,
        processor_level: u16,
        processor_revision: u16,
    }

    #[repr(C)]
    #[allow(dead_code)] // FFI layout
    struct OsVersionInfoW {
        size: u32,
        major: u32,
        minor: u32,
        build: u32,
        platform_id: u32,
        csd_version: [u16; 128],
    }

    #[repr(C)]
    #[allow(dead_code)] // FFI layout (a prefix)
    struct AdapterAddresses {
        length: u32,
        if_index: u32,
        next: *const AdapterAddresses,
        adapter_name: *const u8,
        first_unicast: *const UnicastAddress,
        first_anycast: *const c_void,
        first_multicast: *const c_void,
        first_dns_server: *const c_void,
        dns_suffix: *const u16,
        description: *const u16,
        friendly_name: *const u16,
        physical_address: [u8; 8],
        physical_address_length: u32,
        flags: u32,
        mtu: u32,
        if_type: u32,
        oper_status: i32,
    }

    #[repr(C)]
    #[allow(dead_code)] // FFI layout (a prefix)
    struct UnicastAddress {
        length: u32,
        flags: u32,
        next: *const UnicastAddress,
        sockaddr: *const u8,
        sockaddr_length: i32,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GlobalMemoryStatusEx(buffer: *mut MemoryStatusEx) -> i32;
        fn GetSystemInfo(info: *mut SystemInfo);
        fn GetSystemTimes(idle: *mut u64, kernel: *mut u64, user: *mut u64) -> i32;
        fn GetTickCount64() -> u64;
        fn GetComputerNameExW(kind: i32, buffer: *mut u16, size: *mut u32) -> i32;
    }

    #[link(name = "ntdll")]
    unsafe extern "system" {
        fn RtlGetVersion(info: *mut OsVersionInfoW) -> i32;
    }

    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn RegGetValueW(
            key: isize,
            sub_key: *const u16,
            value: *const u16,
            flags: u32,
            kind: *mut u32,
            data: *mut c_void,
            size: *mut u32,
        ) -> i32;
    }

    #[link(name = "iphlpapi")]
    unsafe extern "system" {
        fn GetAdaptersAddresses(
            family: u32,
            flags: u32,
            reserved: *mut c_void,
            addresses: *mut AdapterAddresses,
            size: *mut u32,
        ) -> u32;
    }

    /// `HKEY_LOCAL_MACHINE` (`(HKEY)(LONG)0x80000002`, sign-extended).
    const HKLM: isize = 0x8000_0002_u32 as i32 as isize;
    const RRF_RT_REG_SZ: u32 = 0x0000_0002;
    const RRF_SUBKEY_WOW6464KEY: u32 = 0x0001_0000;
    const ERROR_MORE_DATA: i32 = 234;
    const ERROR_BUFFER_OVERFLOW: u32 = 111;
    const COMPUTER_NAME_DNS_HOSTNAME: i32 = 1;
    const GAA_FLAGS: u32 = 0x2 | 0x4 | 0x8; // skip anycast, multicast, DNS servers (as libuv)
    const IF_OPER_STATUS_UP: i32 = 1;
    const IF_TYPE_SOFTWARE_LOOPBACK: u32 = 24;
    const AF_INET: u16 = 2;
    const AF_INET_U32: u32 = 2;
    const CURRENT_VERSION: &str = r"SOFTWARE\Microsoft\Windows NT\CurrentVersion";
    const CPU0: &str = r"HARDWARE\DESCRIPTION\System\CentralProcessor\0";

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    /// The text before the first NUL.
    fn from_wide(units: &[u16]) -> String {
        let end = units.iter().position(|u| *u == 0).unwrap_or(units.len());
        String::from_utf16_lossy(&units[..end])
    }

    /// A `REG_SZ` value under HKLM (the 64-bit view).
    fn reg_string(sub_key: &str, value: &str) -> Option<String> {
        let sub = wide(sub_key);
        let name = wide(value);
        let mut buf = vec![0u16; 256];
        for _ in 0..4 {
            let mut size = u32::try_from(buf.len() * 2).ok()?;
            let flags = RRF_RT_REG_SZ | RRF_SUBKEY_WOW6464KEY;
            let data: *mut c_void = buf.as_mut_ptr().cast();
            // SAFETY: the strings are NUL-terminated; `data` holds `size` bytes.
            let status = unsafe {
                RegGetValueW(
                    HKLM,
                    sub.as_ptr(),
                    name.as_ptr(),
                    flags,
                    std::ptr::null_mut(),
                    data,
                    &mut size,
                )
            };
            let units = usize::try_from(size).ok()? / 2;
            match status {
                0 => return Some(from_wide(&buf[..units.min(buf.len())])),
                ERROR_MORE_DATA => buf.resize(units + 1, 0),
                _ => return None,
            }
        }
        None
    }

    pub(super) fn hostname() -> String {
        let mut buf = vec![0u16; 256];
        for _ in 0..3 {
            let Ok(mut size) = u32::try_from(buf.len()) else {
                return String::new();
            };
            // SAFETY: `buf` holds `size` u16s; `size` receives the length (or the need).
            let ok = unsafe {
                GetComputerNameExW(COMPUTER_NAME_DNS_HOSTNAME, buf.as_mut_ptr(), &mut size)
            };
            let size = usize::try_from(size).unwrap_or(0);
            if ok != 0 {
                return from_wide(&buf[..size.min(buf.len())]);
            }
            if size <= buf.len() {
                return String::new();
            }
            buf.resize(size, 0);
        }
        String::new()
    }

    /// `(os.version(), os.release())` as libuv `uv_os_uname`: the product name (Windows 11 for
    /// builds ≥ 22000 that still say 10) and the service pack; `major.minor.build`.
    pub(super) fn os_release() -> (String, String) {
        let mut v = OsVersionInfoW {
            size: u32::try_from(std::mem::size_of::<OsVersionInfoW>()).unwrap_or(0),
            major: 0,
            minor: 0,
            build: 0,
            platform_id: 0,
            csd_version: [0; 128],
        };
        // SAFETY: `v` is an RTL_OSVERSIONINFOW with its size set.
        let status = unsafe { RtlGetVersion(&mut v) };
        if status != 0 {
            return (String::new(), String::new());
        }
        let mut name = reg_string(CURRENT_VERSION, "ProductName").unwrap_or_default();
        if v.major == 10 && v.build >= 22000 {
            if let Some(rest) = name.strip_prefix("Windows 10") {
                name = format!("Windows 11{rest}");
            }
        }
        let csd = from_wide(&v.csd_version);
        if !csd.is_empty() {
            if !name.is_empty() {
                name.push(' ');
            }
            name.push_str(&csd);
        }
        (name, format!("{}.{}.{}", v.major, v.minor, v.build))
    }

    pub(super) fn uptime_sec() -> u64 {
        // SAFETY: no arguments.
        let ms = unsafe { GetTickCount64() };
        (ms + 500) / 1000
    }

    pub(super) fn cpu_model() -> String {
        reg_string(CPU0, "ProcessorNameString").unwrap_or_default()
    }

    pub(super) fn cpu_count() -> u64 {
        let mut info = SystemInfo {
            processor_architecture: 0,
            reserved: 0,
            page_size: 0,
            minimum_application_address: std::ptr::null_mut(),
            maximum_application_address: std::ptr::null_mut(),
            active_processor_mask: 0,
            number_of_processors: 0,
            processor_type: 0,
            allocation_granularity: 0,
            processor_level: 0,
            processor_revision: 0,
        };
        // SAFETY: `info` is a SYSTEM_INFO the call fills.
        unsafe { GetSystemInfo(&mut info) };
        u64::from(info.number_of_processors)
    }

    /// `(os.totalmem(), os.freemem())`.
    pub(super) fn memory() -> (u64, u64) {
        let mut m = MemoryStatusEx {
            length: u32::try_from(std::mem::size_of::<MemoryStatusEx>()).unwrap_or(0),
            memory_load: 0,
            total_phys: 0,
            avail_phys: 0,
            total_page_file: 0,
            avail_page_file: 0,
            total_virtual: 0,
            avail_virtual: 0,
            avail_extended_virtual: 0,
        };
        // SAFETY: `m` is a MEMORYSTATUSEX with its length set.
        let ok = unsafe { GlobalMemoryStatusEx(&mut m) };
        if ok == 0 {
            return (0, 0);
        }
        (m.total_phys, m.avail_phys)
    }

    pub(super) fn cpu_times() -> Option<CpuTimes> {
        let (mut idle, mut kernel, mut user) = (0u64, 0u64, 0u64);
        // SAFETY: three FILETIMEs (8 bytes each, low part first: a u64 on little-endian).
        let ok = unsafe { GetSystemTimes(&mut idle, &mut kernel, &mut user) };
        // Kernel time includes the idle time.
        (ok != 0).then_some(CpuTimes {
            idle,
            total: kernel.saturating_add(user),
        })
    }

    /// Every unicast IPv4 address of the adapters that are up, `(address, loopback)`.
    pub(super) fn addresses() -> Vec<(Ipv4Addr, bool)> {
        let mut size: u32 = 16 * 1024;
        for _ in 0..4 {
            let words = usize::try_from(size).unwrap_or(0).div_ceil(8).max(1);
            let mut buf: Vec<u64> = vec![0; words];
            let first: *mut AdapterAddresses = buf.as_mut_ptr().cast();
            let (null, sz): (_, *mut u32) = (std::ptr::null_mut(), &mut size);
            // SAFETY: `buf` holds `size` bytes, 8-aligned; `size` receives the need.
            let ret = unsafe { GetAdaptersAddresses(AF_INET_U32, GAA_FLAGS, null, first, sz) };
            match ret {
                0 => return walk(&buf),
                ERROR_BUFFER_OVERFLOW => continue,
                _ => return Vec::new(),
            }
        }
        Vec::new()
    }

    fn walk(buf: &[u64]) -> Vec<(Ipv4Addr, bool)> {
        let mut out = Vec::new();
        let mut adapter: *const AdapterAddresses = buf.as_ptr().cast();
        // SAFETY: the list GetAdaptersAddresses wrote into `buf` (its pointers point into it);
        // each sockaddr is `sockaddr_length` bytes long.
        unsafe {
            while !adapter.is_null() {
                let a = &*adapter;
                if a.oper_status == IF_OPER_STATUS_UP {
                    let internal = a.if_type == IF_TYPE_SOFTWARE_LOOPBACK;
                    let mut unicast = a.first_unicast;
                    while !unicast.is_null() {
                        let u = &*unicast;
                        if !u.sockaddr.is_null() && u.sockaddr_length >= 8 {
                            let addr = std::slice::from_raw_parts(u.sockaddr, 8);
                            let family = u16::from_le_bytes([addr[0], addr[1]]);
                            if family == AF_INET {
                                let ip = Ipv4Addr::new(addr[4], addr[5], addr[6], addr[7]);
                                out.push((ip, internal));
                            }
                        }
                        unicast = u.next;
                    }
                }
                adapter = a.next;
            }
        }
        out
    }
}

// ---- unix --------------------------------------------------------------------------------

#[cfg(unix)]
mod unix {
    use std::ffi::CStr;
    use std::net::Ipv4Addr;

    /// A NUL-terminated `c_char` buffer as text.
    pub(super) fn text(buf: &[libc::c_char]) -> String {
        let bytes: Vec<u8> = buf
            .iter()
            .take_while(|c| **c != 0)
            .map(|c| u8::from_ne_bytes(c.to_ne_bytes()))
            .collect();
        String::from_utf8_lossy(&bytes).into_owned()
    }

    pub(super) fn hostname() -> String {
        let mut buf: Vec<libc::c_char> = vec![0; 256];
        // SAFETY: `buf` holds `buf.len()` bytes.
        let rc = unsafe { libc::gethostname(buf.as_mut_ptr(), buf.len()) };
        if rc != 0 {
            return String::new();
        }
        text(&buf)
    }

    /// `(uname().version, uname().release)`.
    pub(super) fn os_release() -> (String, String) {
        // SAFETY: utsname is plain bytes; uname fills it.
        let mut u: libc::utsname = unsafe { std::mem::zeroed() };
        // SAFETY: `u` is a valid utsname.
        if unsafe { libc::uname(&mut u) } != 0 {
            return (String::new(), String::new());
        }
        (text(&u.version), text(&u.release))
    }

    /// The IPv4 addresses of the interfaces that are up and running, `(address, loopback)`,
    /// grouped by interface name (first appearance first), as `os.networkInterfaces()`.
    pub(super) fn addresses() -> Vec<(Ipv4Addr, bool)> {
        let mut head: *mut libc::ifaddrs = std::ptr::null_mut();
        // SAFETY: getifaddrs allocates the list; freed below.
        if unsafe { libc::getifaddrs(&mut head) } != 0 {
            return Vec::new();
        }
        let up = (libc::IFF_UP | libc::IFF_RUNNING) as libc::c_uint;
        let loopback = libc::IFF_LOOPBACK as libc::c_uint;
        let mut groups: Vec<(String, Vec<(Ipv4Addr, bool)>)> = Vec::new();
        let mut cur = head;
        while !cur.is_null() {
            // SAFETY: a node of the list getifaddrs returned (alive until freeifaddrs); its
            // address, when set, is a sockaddr of its family.
            let entry = unsafe {
                let ifa = &*cur;
                cur = ifa.ifa_next;
                let usable = (ifa.ifa_flags & up) == up && !ifa.ifa_addr.is_null();
                if usable && i32::from((*ifa.ifa_addr).sa_family) == libc::AF_INET {
                    let sin = &*ifa.ifa_addr.cast::<libc::sockaddr_in>();
                    let ip = Ipv4Addr::from(u32::from_be(sin.sin_addr.s_addr));
                    let name = CStr::from_ptr(ifa.ifa_name).to_string_lossy().into_owned();
                    Some((name, ip, (ifa.ifa_flags & loopback) != 0))
                } else {
                    None
                }
            };
            let Some((name, ip, internal)) = entry else {
                continue;
            };
            match groups.iter_mut().find(|(n, _)| *n == name) {
                Some((_, list)) => list.push((ip, internal)),
                None => groups.push((name, vec![(ip, internal)])),
            }
        }
        // SAFETY: the list getifaddrs returned, not used after this.
        unsafe { libc::freeifaddrs(head) };
        groups.into_iter().flat_map(|(_, list)| list).collect()
    }
}

// ---- macOS -------------------------------------------------------------------------------

#[cfg(target_os = "macos")]
mod imp {
    use std::ffi::CString;
    use std::net::Ipv4Addr;

    use super::CpuTimes;

    // Mach calls missing from libc (or deprecated there).
    unsafe extern "C" {
        fn mach_host_self() -> u32;
        fn host_statistics(host: u32, flavor: i32, info: *mut i32, count: *mut u32) -> i32;
    }

    const HOST_VM_INFO: i32 = 2;
    const HOST_VM_INFO_COUNT: u32 = 15;
    const HOST_CPU_LOAD_INFO: i32 = 3;
    const HOST_CPU_LOAD_INFO_COUNT: u32 = 4;

    pub(super) fn hostname() -> String {
        super::unix::hostname()
    }

    pub(super) fn os_release() -> (String, String) {
        super::unix::os_release()
    }

    pub(super) fn addresses() -> Vec<(Ipv4Addr, bool)> {
        super::unix::addresses()
    }

    fn sysctl(name: &str) -> Option<Vec<u8>> {
        let cname = CString::new(name).ok()?;
        let mut len: libc::size_t = 0;
        let null = std::ptr::null_mut();
        // SAFETY: a size query (no buffer).
        let rc = unsafe { libc::sysctlbyname(cname.as_ptr(), null, &mut len, null, 0) };
        if rc != 0 {
            return None;
        }
        let mut buf = vec![0u8; len];
        let out = buf.as_mut_ptr().cast();
        // SAFETY: `buf` holds `len` bytes.
        let rc = unsafe { libc::sysctlbyname(cname.as_ptr(), out, &mut len, null, 0) };
        if rc != 0 {
            return None;
        }
        buf.truncate(len);
        Some(buf)
    }

    fn sysctl_u64(name: &str) -> Option<u64> {
        let b = sysctl(name)?;
        match b.len() {
            8 => Some(u64::from_ne_bytes(b[..8].try_into().ok()?)),
            4 => Some(u64::from(u32::from_ne_bytes(b[..4].try_into().ok()?))),
            _ => None,
        }
    }

    pub(super) fn uptime_sec() -> u64 {
        let Some(b) = sysctl("kern.boottime") else {
            return 0;
        };
        let bytes: Option<[u8; 8]> = b.get(..8).and_then(|s| s.try_into().ok());
        let Some(sec) = bytes.map(i64::from_ne_bytes) else {
            return 0;
        };
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        now.saturating_sub(u64::try_from(sec).unwrap_or(0))
    }

    pub(super) fn cpu_model() -> String {
        let b = sysctl("machdep.cpu.brand_string").unwrap_or_default();
        let end = b.iter().position(|c| *c == 0).unwrap_or(b.len());
        String::from_utf8_lossy(&b[..end]).into_owned()
    }

    pub(super) fn cpu_count() -> u64 {
        sysctl_u64("hw.ncpu").unwrap_or(0)
    }

    fn host_info(flavor: i32, count: u32) -> Option<Vec<i32>> {
        let mut info = vec![0i32; usize::try_from(count).ok()?];
        let mut n = count;
        // SAFETY: `info` holds `count` integer_t; the host port is this task's.
        let rc = unsafe { host_statistics(mach_host_self(), flavor, info.as_mut_ptr(), &mut n) };
        (rc == 0).then_some(info)
    }

    /// `(os.totalmem(), os.freemem())`: `hw.memsize`, free pages × page size.
    pub(super) fn memory() -> (u64, u64) {
        let total = sysctl_u64("hw.memsize").unwrap_or(0);
        let info = host_info(HOST_VM_INFO, HOST_VM_INFO_COUNT);
        let pages = info.and_then(|v| v.first().copied()).unwrap_or(0);
        let free = u64::from(u32::from_ne_bytes(pages.to_ne_bytes()));
        // SAFETY: no arguments.
        let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
        (total, free.saturating_mul(u64::try_from(page).unwrap_or(0)))
    }

    /// The host's ticks: user, system, idle, nice.
    pub(super) fn cpu_times() -> Option<CpuTimes> {
        let ticks = host_info(HOST_CPU_LOAD_INFO, HOST_CPU_LOAD_INFO_COUNT)?;
        let t: Vec<u64> = ticks
            .iter()
            .map(|v| u64::from(u32::from_ne_bytes(v.to_ne_bytes())))
            .collect();
        let idle = *t.get(2)?;
        Some(CpuTimes {
            idle,
            total: t.iter().sum(),
        })
    }
}

// ---- other unix (not shipped; enough to build and test) -----------------------------------

#[cfg(all(unix, not(target_os = "macos")))]
mod imp {
    use std::net::Ipv4Addr;

    use super::CpuTimes;

    pub(super) fn hostname() -> String {
        super::unix::hostname()
    }

    pub(super) fn os_release() -> (String, String) {
        super::unix::os_release()
    }

    pub(super) fn addresses() -> Vec<(Ipv4Addr, bool)> {
        super::unix::addresses()
    }

    pub(super) fn uptime_sec() -> u64 {
        0
    }

    pub(super) fn cpu_model() -> String {
        String::new()
    }

    pub(super) fn cpu_count() -> u64 {
        std::thread::available_parallelism().map_or(0, |n| n.get() as u64)
    }

    pub(super) fn memory() -> (u64, u64) {
        (0, 0)
    }

    pub(super) fn cpu_times() -> Option<CpuTimes> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ip_order_and_filters() {
        let ip = |s: &str| s.parse::<Ipv4Addr>().unwrap();
        let raw = vec![
            (ip("127.0.0.1"), true),
            (ip("192.168.1.20"), false),
            (ip("169.254.10.1"), false),
            (ip("100.101.102.103"), false),
            (ip("192.168.1.20"), false),
            (ip("100.128.0.1"), false),
            (ip("10.0.0.24"), false),
            (ip("100.64.0.9"), false),
        ];
        let want = [
            "100.101.102.103",
            "100.64.0.9",
            "192.168.1.20",
            "100.128.0.1",
            "10.0.0.24",
        ];
        assert_eq!(list_ips(&raw), want);
    }

    #[test]
    fn cpu_load_arithmetic() {
        let a = CpuTimes {
            idle: 1000,
            total: 2000,
        };
        let b = CpuTimes {
            idle: 1300,
            total: 2400,
        };
        assert_eq!(cpu_load(a, b), 25.0);
        let c = CpuTimes {
            idle: 1100,
            total: 2300,
        };
        assert_eq!(cpu_load(a, c), 66.7);
        assert_eq!(cpu_load(a, a), 0.0, "no time passed");
        assert_eq!(cpu_load(b, a), 0.0, "never negative");
    }

    #[test]
    fn this_pc() {
        let info = os_info();
        assert!(!info.hostname.is_empty());
        assert!(!info.user.is_empty());
        assert!(info.cpu_count > 0);
        assert!(["x64", "arm64", "ia32"].contains(&info.arch) || !info.arch.is_empty());
        if cfg!(any(windows, target_os = "macos")) {
            assert!(!info.os.is_empty());
            assert!(info.release.contains('.'), "{}", info.release);
            assert!(info.mem_total > info.mem_free && info.mem_free > 0);
            assert!(info.uptime_sec > 0);
            let a = cpu_times().unwrap();
            assert!(a.total >= a.idle && a.total > 0);
        }
    }
}
