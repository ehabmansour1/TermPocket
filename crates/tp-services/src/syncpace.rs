//! The speed caps (2.4, C4.1): the upload and download buckets every sync request passes, the
//! pace classes (Flush > Normal > Bulk), the time spent waiting (`busyMs`) and the localhost proxy
//! for git https downloads.
//!
//! The rates are the handoff settings' (`syncpub::speed`: `kibps`, `dlKibps` of
//! `<data>/sync/handoff.json`; 150 and 300 KiB/s by default), read again at most every 5 s. A
//! thread's class, its preempt flag and whether the user waits for its downloads are thread-local
//! ([`with_class`], [`with_cancel`], [`with_user`]); helper threads start with the defaults unless
//! they are given the caller's context ([`current`], [`with_ctx`]). The download bucket serves its
//! callers in turn, so a whole object never waits behind the proxy's small reads.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::io::{Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError, Weak};
use std::time::{Duration, Instant};

use crate::svccore::Core;
use crate::util::lock;

/// The depth of both buckets.
const BURST: u64 = 256 * 1024;
/// The default rates and their range, KiB/s (`handoff.json`).
const UP_KIBPS: u64 = 150;
const DOWN_KIBPS: u64 = 300;
const KIBPS_MIN: u64 = 16;
const KIBPS_MAX: u64 = 10240;
/// The rates are read again this often.
const RATES_TTL: Duration = Duration::from_secs(5);
/// A waiting caller looks again at least this often (a flush, a preempt, new rates).
const WAIT_SLICE: Duration = Duration::from_millis(200);
/// A caller that gives way to a higher class looks again after this.
const YIELD: Duration = Duration::from_millis(50);
/// `busyMs` is the waiting time in this window.
const BUSY_WINDOW: Duration = Duration::from_secs(60);
const BUSY_KEEP: usize = 1024;
/// A flush window lasts at most this long.
const FLUSH_MAX: Duration = Duration::from_secs(8);
/// The proxy: connections at once, the request head, its waits and the pump's chunk.
const PROXY_CONNS: usize = 16;
const HEAD_MAX: usize = 8 * 1024;
const HEAD_WAIT: Duration = Duration::from_secs(10);
const CONNECT_WAIT: Duration = Duration::from_secs(15);
const PUMP_CHUNK: usize = 16 * 1024;
const HOST_MAX: usize = 253;
/// The only port the proxy tunnels to (https).
const HTTPS_PORT: u16 = 443;
const ESTABLISHED: &[u8] = b"HTTP/1.1 200 Connection established\r\n\r\n";
const REFUSED: &[u8] = b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n";
const NO_ROUTE: &[u8] = b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\n\r\n";
const TOO_MANY: &[u8] = b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\n\r\n";

/// The pace classes, in order of service.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Class {
    /// Not limited while a flush window runs (≤ 8 s), else first in line.
    Flush,
    /// File records, shelf tails, transcript tails.
    Normal,
    /// Seeding and other large first uploads: waits while a Normal or Flush caller waits.
    Bulk,
}

impl Class {
    fn index(self) -> usize {
        match self {
            Class::Flush => 0,
            Class::Normal => 1,
            Class::Bulk => 2,
        }
    }
}

// ---- the thread's context -------------------------------------------------------------------

/// The pace context of a thread: its class, the preempt flag of its work, and whether the user
/// waits for it (its downloads are not limited).
#[derive(Clone, Debug)]
pub(crate) struct Ctx {
    pub class: Class,
    pub cancel: Option<Arc<AtomicBool>>,
    pub user: bool,
}

impl Default for Ctx {
    fn default() -> Ctx {
        Ctx {
            class: Class::Normal,
            cancel: None,
            user: false,
        }
    }
}

impl Ctx {
    fn cancelled(&self) -> bool {
        let flag = self.cancel.as_ref();
        flag.is_some_and(|f| f.load(Ordering::SeqCst))
    }
}

thread_local! {
    static CTX: RefCell<Ctx> = RefCell::new(Ctx::default());
}

/// Puts the previous context back when dropped (also when `f` unwinds).
struct Restore(Option<Ctx>);

impl Drop for Restore {
    fn drop(&mut self) {
        if let Some(old) = self.0.take() {
            CTX.set(old);
        }
    }
}

/// This thread's pace context (to hand to helper threads).
pub(crate) fn current() -> Ctx {
    CTX.with_borrow(Ctx::clone)
}

/// Runs `f` with the pace context `cx` on this thread.
pub(crate) fn with_ctx<T>(cx: Ctx, f: impl FnOnce() -> T) -> T {
    let _restore = Restore(Some(CTX.replace(cx)));
    f()
}

/// Runs `f` with pace class `class` on this thread.
pub(crate) fn with_class<T>(class: Class, f: impl FnOnce() -> T) -> T {
    let cx = Ctx { class, ..current() };
    with_ctx(cx, f)
}

/// Runs `f` as preemptible work: once `flag` is set, [`pace`] returns at once and [`cancelled`]
/// is true (the object uploads stop between objects).
pub(crate) fn with_cancel<T>(flag: Arc<AtomicBool>, f: impl FnOnce() -> T) -> T {
    let cx = Ctx {
        cancel: Some(flag),
        ..current()
    };
    with_ctx(cx, f)
}

/// The work of this thread was preempted.
pub(crate) fn cancelled() -> bool {
    CTX.with_borrow(Ctx::cancelled)
}

/// Runs `f` as work the user waits for (Continue, Take back): its downloads do not wait for the
/// download bucket, which caps the background work (a mirror's clones, the Gets).
pub(crate) fn with_user<T>(f: impl FnOnce() -> T) -> T {
    let cx = Ctx {
        user: true,
        ..current()
    };
    with_ctx(cx, f)
}

// ---- the buckets (pure: the clock is a parameter) ---------------------------------------------

/// One direction's token bucket.
#[derive(Debug, Clone)]
struct Bucket {
    /// Bytes per second; `None` is not limited.
    rate: Option<u64>,
    /// What may go now; negative after a request larger than the burst (the next callers wait
    /// for it).
    tokens: f64,
    at: Option<Instant>,
}

impl Bucket {
    fn new(rate: Option<u64>) -> Bucket {
        Bucket {
            rate,
            tokens: BURST as f64,
            at: None,
        }
    }

    fn refill(&mut self, now: Instant, rate: u64) {
        if let Some(at) = self.at {
            let secs = now.saturating_duration_since(at).as_secs_f64();
            self.tokens = (self.tokens + secs * rate as f64).min(BURST as f64);
        }
        self.at = Some(now);
    }

    /// Takes `bytes` now, or says how long to wait. A request larger than the burst goes once
    /// the bucket is full.
    fn take(&mut self, now: Instant, bytes: u64) -> Result<(), Duration> {
        let Some(rate) = self.rate.filter(|r| *r > 0) else {
            return Ok(());
        };
        self.refill(now, rate);
        let need = bytes.min(BURST) as f64;
        if self.tokens >= need {
            self.tokens -= bytes as f64;
            return Ok(());
        }
        let secs = (need - self.tokens) / rate as f64;
        let wait = Duration::try_from_secs_f64(secs).unwrap_or(WAIT_SLICE);
        Err(wait.max(Duration::from_millis(1)))
    }
}

/// Both buckets, the callers waiting per class and the waiting time.
#[derive(Debug)]
struct PaceState {
    up: Bucket,
    down: Bucket,
    /// Upload callers waiting, per class (Flush, Normal, Bulk).
    waiting: [u32; 3],
    /// Since when an upload caller waits (any), and the earlier waits (start, end).
    wait_since: Option<Instant>,
    waits: VecDeque<(Instant, Instant)>,
    /// The end of the flush window.
    flush_until: Option<Instant>,
    /// When the rates were read; `fixed`: never from the file (tests).
    rates_at: Option<Instant>,
    fixed: bool,
    /// The download callers in turn (their tickets, the first one is served), and the next
    /// ticket: a request waits only for the ones before it.
    down_line: VecDeque<u64>,
    down_next: u64,
}

impl PaceState {
    fn new(up: Option<u64>, down: Option<u64>) -> PaceState {
        PaceState {
            up: Bucket::new(up),
            down: Bucket::new(down),
            waiting: [0; 3],
            wait_since: None,
            waits: VecDeque::new(),
            flush_until: None,
            rates_at: None,
            fixed: false,
            down_line: VecDeque::new(),
            down_next: 0,
        }
    }

    /// A download caller's turn (its ticket).
    fn line_up(&mut self) -> u64 {
        let ticket = self.down_next;
        self.down_next = self.down_next.wrapping_add(1);
        self.down_line.push_back(ticket);
        ticket
    }

    /// May the download with `ticket` take `bytes` now? Only the first in line may.
    fn try_down(&mut self, now: Instant, ticket: u64, bytes: u64) -> Result<(), Duration> {
        if self.down_line.front() != Some(&ticket) {
            return Err(WAIT_SLICE);
        }
        self.down.take(now, bytes)
    }

    fn leave_line(&mut self, ticket: u64) {
        self.down_line.retain(|t| *t != ticket);
    }

    fn flushing(&self, now: Instant) -> bool {
        self.flush_until.is_some_and(|t| now < t)
    }

    /// May an upload of `class` send `bytes` now? Flush is not limited in its window, and Normal
    /// work then counts as part of the flush (its helper threads have no class); otherwise each
    /// class gives way to the waiting callers of the classes above it.
    fn try_up(&mut self, now: Instant, bytes: u64, class: Class) -> Result<(), Duration> {
        let flushing = self.flushing(now);
        let above: u32 = self.waiting.iter().take(class.index()).sum();
        match class {
            Class::Flush | Class::Normal if flushing => return Ok(()),
            Class::Normal | Class::Bulk if above > 0 => return Err(YIELD),
            _ => {}
        }
        self.up.take(now, bytes)
    }

    fn enter(&mut self, class: Class, now: Instant) {
        if self.waiting.iter().sum::<u32>() == 0 {
            self.wait_since = Some(now);
        }
        if let Some(n) = self.waiting.get_mut(class.index()) {
            *n += 1;
        }
    }

    fn leave(&mut self, class: Class, now: Instant) {
        if let Some(n) = self.waiting.get_mut(class.index()) {
            *n = n.saturating_sub(1);
        }
        if self.waiting.iter().sum::<u32>() > 0 {
            return;
        }
        if let Some(since) = self.wait_since.take() {
            self.waits.push_back((since, now));
        }
        while self.waits.len() > BUSY_KEEP {
            self.waits.pop_front();
        }
    }

    /// The time some upload caller waited in the last 60 s, in ms (`busyMs`, C4.2).
    fn busy_ms(&mut self, now: Instant) -> u64 {
        let from = now.checked_sub(BUSY_WINDOW);
        if let Some(from) = from {
            self.waits.retain(|(_, end)| *end > from);
        }
        let clip = |t: Instant| from.map_or(t, |f| t.max(f));
        let mut total = Duration::ZERO;
        for (start, end) in &self.waits {
            total += end.saturating_duration_since(clip(*start));
        }
        if let Some(since) = self.wait_since {
            total += now.saturating_duration_since(clip(since));
        }
        u64::try_from(total.as_millis()).unwrap_or(u64::MAX)
    }
}

/// The rates (KiB/s: upload, download) in bytes per second, within their range.
fn rates_of((up, down): (u32, u32)) -> (u64, u64) {
    let bytes = |kibps: u32| u64::from(kibps).clamp(KIBPS_MIN, KIBPS_MAX) * 1024;
    (bytes(up), bytes(down))
}

// ---- the pacer of a Core ----------------------------------------------------------------------

/// The buckets (`Core::pace`) and the proxy's port.
pub(crate) struct Pacer {
    state: Mutex<PaceState>,
    changed: Condvar,
    proxy: Mutex<Option<u16>>,
    conns: Arc<AtomicUsize>,
}

impl Default for Pacer {
    fn default() -> Pacer {
        let up = Some(UP_KIBPS * 1024);
        let down = Some(DOWN_KIBPS * 1024);
        Pacer {
            state: Mutex::new(PaceState::new(up, down)),
            changed: Condvar::new(),
            proxy: Mutex::new(None),
            conns: Arc::new(AtomicUsize::new(0)),
        }
    }
}

impl Pacer {
    /// Fixed rates in bytes per second (`None`: not limited); `handoff.json` is not read any
    /// more (tests).
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn set_rates(&self, up: Option<u64>, down: Option<u64>) {
        {
            let mut st = lock(&self.state);
            st.fixed = true;
            st.up.rate = up;
            st.down.rate = down;
        }
        self.changed.notify_all();
    }
}

/// Reads the rates again when they are older than 5 s (never with the pace lock held).
fn refresh_rates(core: &Core) {
    let stale = {
        let st = lock(&core.pace.state);
        !st.fixed && st.rates_at.is_none_or(|t| t.elapsed() >= RATES_TTL)
    };
    if !stale {
        return;
    }
    let (up, down) = rates_of(crate::syncpub::speed(core));
    let mut st = lock(&core.pace.state);
    if st.fixed {
        return;
    }
    st.rates_at = Some(Instant::now());
    st.up.rate = Some(up);
    st.down.rate = Some(down);
}

/// Blocks until `bytes` fit the upload bucket (the class comes from [`with_class`], default
/// `Normal`). Preempted work returns at once.
pub(crate) fn pace(core: &Core, bytes: usize) {
    refresh_rates(core);
    let cx = current();
    let bytes = bytes as u64;
    let p = &core.pace;
    let mut st = lock(&p.state);
    let mut entered = false;
    loop {
        if cx.cancelled() || core.is_stopping() {
            break;
        }
        let now = Instant::now();
        let wait = match st.try_up(now, bytes, cx.class) {
            Ok(()) => break,
            Err(wait) => wait,
        };
        if !entered {
            st.enter(cx.class, now);
            entered = true;
        }
        let waited = p.changed.wait_timeout(st, wait.min(WAIT_SLICE));
        st = waited.unwrap_or_else(PoisonError::into_inner).0;
    }
    if entered {
        st.leave(cx.class, Instant::now());
        drop(st);
        p.changed.notify_all();
    }
}

/// Blocks until `bytes` fit the download bucket, the callers in turn (the proxy's small reads
/// never keep a whole object waiting). Work the user waits for ([`with_user`]) is not limited.
pub(crate) fn pace_down(core: &Core, bytes: usize) {
    if current().user {
        return;
    }
    refresh_rates(core);
    let bytes = bytes as u64;
    let p = &core.pace;
    let mut st = lock(&p.state);
    let ticket = st.line_up();
    loop {
        if core.is_stopping() {
            break;
        }
        let wait = match st.try_down(Instant::now(), ticket, bytes) {
            Ok(()) => break,
            Err(wait) => wait,
        };
        let waited = p.changed.wait_timeout(st, wait.min(WAIT_SLICE));
        st = waited.unwrap_or_else(PoisonError::into_inner).0;
    }
    st.leave_line(ticket);
    drop(st);
    p.changed.notify_all();
}

/// A flush runs until `until` (at most 8 s from now; `None` ends it): Flush work is not limited
/// meanwhile.
pub(crate) fn flush_window(core: &Core, until: Option<Instant>) {
    {
        let mut st = lock(&core.pace.state);
        let cap = Instant::now() + FLUSH_MAX;
        st.flush_until = until.map(|t| t.min(cap));
    }
    core.pace.changed.notify_all();
}

/// The time upload work waited for the bucket in the last 60 s, in ms (`speed.busyMs`, C4.2).
pub(crate) fn busy_ms(core: &Core) -> u64 {
    lock(&core.pace.state).busy_ms(Instant::now())
}

/// Upload work other than seeding (Flush or Normal) waits for the speed limit now: the mirror's
/// downloads wait meanwhile (C6.6). Bulk work alone never holds them back.
pub(crate) fn uploads_waiting(core: &Core) -> bool {
    let st = lock(&core.pace.state);
    waiting_ahead_of(&st.waiting, Class::Bulk)
}

/// Callers of a class above `class` are waiting.
fn waiting_ahead_of(waiting: &[u32; 3], class: Class) -> bool {
    waiting.iter().take(class.index()).sum::<u32>() > 0
}

// ---- the download proxy -----------------------------------------------------------------------

/// The port of the localhost-only CONNECT proxy for git https downloads (started on first use).
/// It tunnels only to port 443, and the bytes it brings in pass the download bucket.
pub(crate) fn proxy_port(core: &Arc<Core>) -> Option<u16> {
    let mut slot = lock(&core.pace.proxy);
    if let Some(port) = *slot {
        return Some(port);
    }
    let listener = match TcpListener::bind(("127.0.0.1", 0)) {
        Ok(l) => l,
        Err(e) => {
            core.log(&format!("sync: the download proxy could not start: {e}"));
            return None;
        }
    };
    let port = listener.local_addr().ok()?.port();
    let weak = Arc::downgrade(core);
    let conns = Arc::clone(&core.pace.conns);
    let spawned = std::thread::Builder::new()
        .name("tp-proxy".to_string())
        .spawn(move || accept_loop(&listener, &weak, &conns));
    if let Err(e) = spawned {
        core.log(&format!("sync: the download proxy could not start: {e}"));
        return None;
    }
    *slot = Some(port);
    Some(port)
}

fn accept_loop(listener: &TcpListener, weak: &Weak<Core>, conns: &Arc<AtomicUsize>) {
    for stream in listener.incoming() {
        let Some(core) = weak.upgrade() else {
            return;
        };
        if core.is_stopping() {
            return;
        }
        drop(core);
        let Ok(mut stream) = stream else {
            std::thread::sleep(YIELD);
            continue;
        };
        if conns.fetch_add(1, Ordering::SeqCst) >= PROXY_CONNS {
            conns.fetch_sub(1, Ordering::SeqCst);
            let _ = stream.write_all(TOO_MANY);
            continue;
        }
        let (conn_core, count) = (weak.clone(), Arc::clone(conns));
        let spawned = std::thread::Builder::new()
            .name("tp-proxy-conn".to_string())
            .spawn(move || {
                serve(stream, &conn_core);
                count.fetch_sub(1, Ordering::SeqCst);
            });
        if spawned.is_err() {
            conns.fetch_sub(1, Ordering::SeqCst);
        }
    }
}

/// The host of a `CONNECT <host>:443 HTTP/1.x` request head (lower case); anything else is
/// refused.
fn parse_connect(head: &str) -> Option<String> {
    let line = head.lines().next()?;
    let mut parts = line.split(' ');
    let (method, target, version) = (parts.next()?, parts.next()?, parts.next()?);
    if method != "CONNECT" || !version.starts_with("HTTP/1.") || parts.next().is_some() {
        return None;
    }
    let (host, port) = target.rsplit_once(':')?;
    if port.parse::<u16>().ok() != Some(HTTPS_PORT) || !valid_host(host) {
        return None;
    }
    Some(host.to_ascii_lowercase())
}

/// A DNS name (letters, digits, '-' and '.'), at most 253 characters.
fn valid_host(host: &str) -> bool {
    let label = |l: &str| {
        let chars = l.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-');
        !l.is_empty() && l.len() <= 63 && chars
    };
    !host.is_empty() && host.len() <= HOST_MAX && host.split('.').all(label)
}

/// The request head up to its blank line, and the bytes read after it.
fn read_head(client: &mut TcpStream) -> Option<(String, Vec<u8>)> {
    let mut buf: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 1024];
    loop {
        let n = client.read(&mut chunk).ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(chunk.get(..n)?);
        if let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            let rest = buf.split_off(end + 4);
            return Some((String::from_utf8_lossy(&buf).into_owned(), rest));
        }
        if buf.len() > HEAD_MAX {
            return None;
        }
    }
}

fn connect(host: &str) -> Option<TcpStream> {
    let addrs = (host, HTTPS_PORT).to_socket_addrs().ok()?;
    for addr in addrs {
        if let Ok(s) = TcpStream::connect_timeout(&addr, CONNECT_WAIT) {
            return Some(s);
        }
    }
    None
}

/// One proxy connection: the CONNECT, then both directions until one side closes.
fn serve(mut client: TcpStream, weak: &Weak<Core>) {
    let _ = client.set_read_timeout(Some(HEAD_WAIT));
    let Some((head, rest)) = read_head(&mut client) else {
        return;
    };
    let Some(host) = parse_connect(&head) else {
        let _ = client.write_all(REFUSED);
        return;
    };
    let Some(server) = connect(&host) else {
        let _ = client.write_all(NO_ROUTE);
        return;
    };
    if client.write_all(ESTABLISHED).is_err() {
        return;
    }
    let _ = client.set_read_timeout(None);
    let (Ok(from_client), Ok(to_server)) = (client.try_clone(), server.try_clone()) else {
        return;
    };
    let up = std::thread::Builder::new()
        .name("tp-proxy-up".to_string())
        .spawn(move || pump_up(from_client, to_server, &rest));
    pump_down(&server, &client, weak);
    let _ = client.shutdown(Shutdown::Both);
    let _ = server.shutdown(Shutdown::Both);
    if let Ok(up) = up {
        let _ = up.join();
    }
}

/// Client → server, not paced (requests are small).
fn pump_up(mut from: TcpStream, mut to: TcpStream, rest: &[u8]) {
    if !rest.is_empty() && to.write_all(rest).is_err() {
        return;
    }
    let mut buf = vec![0u8; PUMP_CHUNK];
    loop {
        let n = match from.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => n,
        };
        let Some(part) = buf.get(..n) else {
            break;
        };
        if to.write_all(part).is_err() {
            break;
        }
    }
    let _ = to.shutdown(Shutdown::Write);
}

/// Server → client, through the download bucket.
fn pump_down(from: &TcpStream, to: &TcpStream, weak: &Weak<Core>) {
    let (mut from, mut to) = (from, to);
    let mut buf = vec![0u8; PUMP_CHUNK];
    loop {
        let n = match from.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => n,
        };
        match weak.upgrade() {
            Some(core) => pace_down(&core, n),
            None => break,
        }
        let Some(part) = buf.get(..n) else {
            break;
        };
        if to.write_all(part).is_err() {
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::svccore::test_core;

    const KIB: u64 = 1024;

    #[test]
    fn the_bucket_keeps_the_rate_and_the_burst() {
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        let mut b = Bucket::new(Some(100 * KIB));
        // A full bucket: the burst goes at once, then 100 KiB per second.
        assert!(b.take(at(0), BURST).is_ok());
        let wait = b.take(at(0), 100 * KIB).unwrap_err();
        assert!(wait >= Duration::from_millis(990) && wait <= Duration::from_millis(1010));
        assert!(b.take(at(500), 100 * KIB).is_err());
        assert!(b.take(at(1000), 100 * KIB).is_ok());
        // Refills stop at the burst.
        assert!(b.take(at(60_000), BURST).is_ok());
        assert!(b.take(at(60_000), 1).is_err());
        // A request larger than the burst goes once the bucket is full; the next ones wait.
        let mut big = Bucket::new(Some(100 * KIB));
        assert!(big.take(at(0), 1024 * KIB).is_ok());
        let wait = big.take(at(0), 1).unwrap_err();
        assert!(wait >= Duration::from_secs(7), "{wait:?}");
        // Not limited.
        let mut free = Bucket::new(None);
        for _ in 0..100 {
            assert!(free.take(at(0), 100 * 1024 * KIB).is_ok());
        }
    }

    #[test]
    fn classes_are_served_in_order_and_flush_is_free_in_its_window() {
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        let mut st = PaceState::new(Some(100 * KIB), Some(300 * KIB));
        // Bulk gives way while a Normal caller waits, even with tokens left.
        st.enter(Class::Normal, at(0));
        assert_eq!(st.try_up(at(0), KIB, Class::Bulk), Err(YIELD));
        assert!(st.try_up(at(0), KIB, Class::Normal).is_ok());
        st.leave(Class::Normal, at(0));
        assert!(st.try_up(at(0), KIB, Class::Bulk).is_ok());
        // Normal gives way to a waiting Flush caller; Flush gives way to nobody.
        st.enter(Class::Flush, at(0));
        assert_eq!(st.try_up(at(0), KIB, Class::Normal), Err(YIELD));
        assert_eq!(st.try_up(at(0), KIB, Class::Bulk), Err(YIELD));
        assert!(st.try_up(at(0), KIB, Class::Flush).is_ok());
        st.leave(Class::Flush, at(0));
        // Flush (and the flush's Normal helpers) are not limited in the window; Bulk is.
        st.up.tokens = 0.0;
        assert!(st.try_up(at(0), KIB, Class::Flush).is_err());
        st.flush_until = Some(at(8000));
        for _ in 0..50 {
            assert!(st.try_up(at(10), 1024 * KIB, Class::Flush).is_ok());
            assert!(st.try_up(at(10), 1024 * KIB, Class::Normal).is_ok());
        }
        assert!(st.try_up(at(10), 2 * KIB, Class::Bulk).is_err());
        // After the window, Flush is limited like the others.
        st.up.tokens = 0.0;
        st.up.at = Some(at(8000));
        assert!(st.try_up(at(8000), 100 * KIB, Class::Flush).is_err());
        // The download bucket is separate.
        assert!(st.down.take(at(8000), BURST).is_ok());
        let wait = st.down.take(at(8000), 150 * KIB).unwrap_err();
        assert!(wait >= Duration::from_millis(490) && wait <= Duration::from_millis(510));
        assert!(st.down.take(at(8500), 150 * KIB).is_ok());
    }

    #[test]
    fn busy_time_is_the_waiting_of_the_last_minute() {
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        let mut st = PaceState::new(Some(KIB), None);
        assert_eq!(st.busy_ms(at(0)), 0);
        // Two callers waiting at once count once.
        st.enter(Class::Normal, at(1));
        st.enter(Class::Bulk, at(2));
        st.leave(Class::Normal, at(3));
        assert_eq!(st.busy_ms(at(4)), 3000);
        st.leave(Class::Bulk, at(5));
        assert_eq!(st.busy_ms(at(10)), 4000);
        st.enter(Class::Normal, at(20));
        st.leave(Class::Normal, at(30));
        assert_eq!(st.busy_ms(at(30)), 14_000);
        // Older than 60 s: gone, and clipped at the window's start.
        assert_eq!(st.busy_ms(at(63)), 12_000);
        assert_eq!(st.busy_ms(at(66)), 10_000);
        assert_eq!(st.busy_ms(at(85)), 5000);
        assert_eq!(st.busy_ms(at(200)), 0);
    }

    #[test]
    fn only_waiting_edits_hold_the_downloads_back() {
        assert!(!waiting_ahead_of(&[0, 0, 3], Class::Bulk));
        assert!(waiting_ahead_of(&[0, 1, 0], Class::Bulk));
        assert!(waiting_ahead_of(&[1, 0, 2], Class::Bulk));
        let (core, base) = test_core("pace-waiting");
        assert!(!uploads_waiting(&core));
        lock(&core.pace.state).enter(Class::Bulk, Instant::now());
        assert!(!uploads_waiting(&core), "a seed alone");
        lock(&core.pace.state).enter(Class::Normal, Instant::now());
        assert!(uploads_waiting(&core));
        lock(&core.pace.state).leave(Class::Normal, Instant::now());
        assert!(!uploads_waiting(&core));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn rates_come_from_the_handoff_file_within_their_range() {
        assert_eq!(rates_of((64, 99_999)), (64 * KIB, KIBPS_MAX * KIB));
        assert_eq!(rates_of((1, 300)), (KIBPS_MIN * KIB, DOWN_KIBPS * KIB));
        let (core, base) = test_core("pace-rates");
        let dir = core.data_dir.join("sync");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("handoff.json"), br#"{"v":1,"kibps":32}"#).unwrap();
        // The test cores are not limited; a real one reads the file.
        lock(&core.pace.state).fixed = false;
        refresh_rates(&core);
        assert_eq!(lock(&core.pace.state).up.rate, Some(32 * KIB));
        assert_eq!(lock(&core.pace.state).down.rate, Some(DOWN_KIBPS * KIB));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn the_context_is_per_thread_and_preempts() {
        assert_eq!(current().class, Class::Normal);
        let flag = Arc::new(AtomicBool::new(false));
        with_class(Class::Bulk, || {
            assert_eq!(current().class, Class::Bulk);
            with_cancel(Arc::clone(&flag), || {
                assert!(!cancelled());
                flag.store(true, Ordering::SeqCst);
                assert!(cancelled());
                assert_eq!(current().class, Class::Bulk);
                // Another thread starts with the defaults, unless it is given the context.
                let cx = current();
                std::thread::scope(|s| {
                    s.spawn(|| assert!(!cancelled()));
                    s.spawn(|| with_ctx(cx, || assert!(cancelled())));
                });
            });
            assert!(!cancelled());
        });
        assert_eq!(current().class, Class::Normal);
        // Preempted work does not wait for the bucket.
        let (core, base) = test_core("pace-cancel");
        core.pace.set_rates(Some(KIB), None);
        pace(&core, 2 * BURST as usize);
        let started = Instant::now();
        with_cancel(Arc::clone(&flag), || pace(&core, BURST as usize));
        assert!(started.elapsed() < Duration::from_secs(2));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn a_normal_caller_gets_ahead_of_bulk_work() {
        // A slow bucket: Bulk waits behind a Normal caller (the fake clock is the real one).
        let (core, base) = test_core("pace-order");
        core.pace.set_rates(Some(256 * KIB), None);
        pace(&core, BURST as usize);
        let order = Mutex::new(Vec::new());
        std::thread::scope(|s| {
            s.spawn(|| {
                with_class(Class::Bulk, || pace(&core, 128 * KIB as usize));
                lock(&order).push("bulk");
            });
            std::thread::sleep(Duration::from_millis(50));
            s.spawn(|| {
                pace(&core, 128 * KIB as usize);
                lock(&order).push("normal");
            });
        });
        assert_eq!(*lock(&order), vec!["normal", "bulk"]);
        assert!(busy_ms(&core) > 0);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn a_whole_object_gets_its_turn_while_the_proxy_pumps() {
        // A line faster than the cap: the proxy reads 16 KiB at a time, with no pause between.
        let (core, base) = test_core("pace-down-turns");
        core.pace.set_rates(None, Some(1024 * KIB));
        pace_down(&core, BURST as usize);
        let stop = AtomicBool::new(false);
        let took = std::thread::scope(|s| {
            s.spawn(|| {
                let started = Instant::now();
                while !stop.load(Ordering::SeqCst) && started.elapsed() < Duration::from_secs(10) {
                    pace_down(&core, PUMP_CHUNK);
                }
            });
            std::thread::sleep(Duration::from_millis(100));
            let started = Instant::now();
            pace_down(&core, BURST as usize);
            let took = started.elapsed();
            stop.store(true, Ordering::SeqCst);
            took
        });
        // Its turn comes right after the read before it: one burst at 1 MiB/s (about 0.25 s).
        assert!(took < Duration::from_secs(4), "{took:?}");
        assert!(lock(&core.pace.state).down_line.is_empty());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn downloads_the_user_waits_for_are_not_limited() {
        let (core, base) = test_core("pace-down-user");
        core.pace.set_rates(None, Some(16 * KIB));
        pace_down(&core, BURST as usize);
        // Continue's transcript (1 MiB) at 16 KiB/s would wait about a minute.
        let started = Instant::now();
        with_user(|| {
            assert!(current().user);
            pace_down(&core, 4 * BURST as usize);
        });
        assert!(started.elapsed() < Duration::from_secs(2));
        assert!(!current().user, "only inside");
        // A helper thread given the context counts too.
        let cx = with_user(current);
        std::thread::scope(|s| {
            s.spawn(|| with_ctx(cx, || assert!(current().user)));
        });
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn the_proxy_only_tunnels_https() {
        assert_eq!(
            parse_connect("CONNECT github.com:443 HTTP/1.1\r\nHost: github.com:443\r\n"),
            Some("github.com".to_string())
        );
        assert_eq!(
            parse_connect("CONNECT Example.COM:443 HTTP/1.0"),
            Some("example.com".to_string())
        );
        for bad in [
            "CONNECT example.com:80 HTTP/1.1",
            "CONNECT example.com HTTP/1.1",
            "GET http://example.com/ HTTP/1.1",
            "CONNECT [::1]:443 HTTP/1.1",
            "CONNECT exa_mple.com:443 HTTP/1.1",
            "CONNECT example.com:443 HTTP/2",
            "CONNECT example.com:443 HTTP/1.1 x",
            "",
        ] {
            assert_eq!(parse_connect(bad), None, "{bad}");
        }
        assert!(valid_host("a-b.example.com"));
        assert!(!valid_host(&"a".repeat(64)));
        assert!(!valid_host("a..b"));
        // A real proxy on 127.0.0.1 refuses another port.
        let (core, base) = test_core("pace-proxy");
        let port = proxy_port(&core).unwrap();
        assert_eq!(proxy_port(&core), Some(port));
        let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        let ssh = b"CONNECT 127.0.0.1:22 HTTP/1.1\r\n\r\n";
        s.write_all(ssh).unwrap();
        let mut answer = String::new();
        let _ = s.read_to_string(&mut answer);
        assert!(answer.starts_with("HTTP/1.1 403"), "{answer}");
        let _ = std::fs::remove_dir_all(&base);
    }
}
