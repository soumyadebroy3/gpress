//! Threads for independent pieces of work, with the standard library only.
//!
//! Results never depend on the number of threads: work is cut into the same pieces whatever the count, and
//! the results are put together in their original order. A `Pool` is shared by everything one job does
//! (the streams of a PDF and the segments of each stream), so the job never runs more threads than asked.
//! A thread the system refuses (thread or process limits) is no loss: the calling thread does the work.

use std::cell::Cell;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{Scope, ScopedJoinHandle};

/// The most threads a pool runs, whatever it is asked for.
pub const MAX_THREADS: usize = 64;

/// The threads one job may use at the same time. The calling thread always works; the pool counts the
/// others that may join it.
#[derive(Debug)]
pub struct Pool {
    free: AtomicUsize,
    threads: usize,
    /// Set when the system refused a thread: the job goes on with the threads it has.
    refused: AtomicBool,
    /// Pieces of the job's maps not started yet (see `spare`).
    waiting: AtomicUsize,
    /// Callers waiting for the slot they lent (see `map`), and slots handed to them.
    lent: Mutex<(usize, usize)>,
    back: Condvar,
    /// Helper threads alive now (tests only).
    #[cfg(test)]
    live: AtomicUsize,
}

impl Pool {
    /// A pool for `threads` threads in all (at least 1: the caller, at most [`MAX_THREADS`]).
    pub fn new(threads: usize) -> Arc<Pool> {
        let threads = threads.clamp(1, MAX_THREADS);
        Arc::new(Pool {
            free: AtomicUsize::new(threads - 1),
            threads,
            refused: AtomicBool::new(false),
            waiting: AtomicUsize::new(0),
            lent: Mutex::new((0, 0)),
            back: Condvar::new(),
            #[cfg(test)]
            live: AtomicUsize::new(0),
        })
    }

    fn take(&self) -> bool {
        !self.refused.load(Ordering::Relaxed) && self.take_free()
    }

    /// Up to `most` free slots at once (none after a refused thread).
    fn take_up_to(&self, most: usize) -> usize {
        if self.refused.load(Ordering::Relaxed) {
            return 0;
        }
        let mut free = self.free.load(Ordering::Acquire);
        while free > 0 && most > 0 {
            let got = free.min(most);
            match self.free.compare_exchange_weak(free, free - got, Ordering::AcqRel, Ordering::Acquire) {
                Ok(_) => return got,
                Err(now) => free = now,
            }
        }
        0
    }

    /// A free slot, if there is one (also after a refused thread).
    fn take_free(&self) -> bool {
        // One slot less, unless none is free (a plain compare-and-swap loop).
        let mut free = self.free.load(Ordering::Acquire);
        while free > 0 {
            match self.free.compare_exchange_weak(free, free - 1, Ordering::AcqRel, Ordering::Acquire) {
                Ok(_) => return true,
                Err(now) => free = now,
            }
        }
        false
    }

    fn give(&self) {
        self.free.fetch_add(1, Ordering::AcqRel);
    }

    /// Gives a slot back: to a caller waiting for the one it lent first, else to the pool.
    fn release(&self) {
        let mut lent = self.lent.lock().unwrap_or_else(|e| e.into_inner());
        if lent.0 > 0 {
            lent.0 -= 1;
            lent.1 += 1;
            self.back.notify_one();
        } else {
            self.give();
        }
    }

    /// Takes back the slot a caller lent: a free one, else the next one given back. (While a caller waits
    /// here no slot is free, since `release` hands every slot to the waiting callers first.)
    fn take_back(&self) {
        #[cfg(test)]
        jitter::pause();
        let mut lent = self.lent.lock().unwrap_or_else(|e| e.into_inner());
        if self.take_free() {
            return;
        }
        lent.0 += 1;
        while lent.1 == 0 {
            lent = self.back.wait(lent).unwrap_or_else(|e| e.into_inner());
        }
        lent.1 -= 1;
    }

    /// A helper thread running `work`, if a slot is free and the system gives a thread.
    fn helper<'scope>(&'scope self, s: &'scope Scope<'scope, '_>, work: impl FnOnce() + Send + 'scope) -> bool {
        self.take() && self.start(s, work)
    }

    /// A helper thread running `work` on a slot already taken, if the system gives a thread (else the slot
    /// goes back).
    fn start<'scope>(&'scope self, s: &'scope Scope<'scope, '_>, work: impl FnOnce() + Send + 'scope) -> bool {
        let slot = Slot(self);
        // Refused: the closure, slot included, is dropped, so the slot goes back.
        let ok = spawn(s, move || {
            let _slot = slot;
            #[cfg(test)]
            let _live = tests::Live::new(&self.live);
            work();
        })
        .is_some();
        if !ok {
            self.refused.store(true, Ordering::Relaxed);
        }
        ok
    }
}

/// The most threads the default gives. What a PDF's stream jobs decode at once is held to a budget
/// ([`map_within`]), but each thread still has an encoder's working set and, with glibc, a heap of its own, and
/// more than 8 cores have not been measured, so the default stops at 8. A count the caller gives can be anything
/// up to `api::MAX_THREADS`.
pub const DEFAULT_MAX: usize = 8;

/// The default thread count: every core the machine offers, at most `DEFAULT_MAX`.
pub fn default_threads() -> usize {
    threads_for(std::thread::available_parallelism().ok().map(|n| n.get()))
}

/// The thread count for a machine that offers `cores` (unknown: 1), within 1 to `DEFAULT_MAX`.
fn threads_for(cores: Option<usize>) -> usize {
    cores.unwrap_or(1).clamp(1, DEFAULT_MAX)
}

/// What each helper thread's heap reserves of the address space: glibc gives a thread an arena of its own, a heap
/// of 64 MiB on a 64-bit machine (`HEAP_MAX_SIZE`), mapped whole whatever is used of it. Other allocators: 0.
const THREAD_HEAP: usize =
    if cfg!(all(target_os = "linux", target_env = "gnu", target_pointer_width = "64")) { 64 << 20 } else { 0 };

/// How many of `threads` (1 to [`MAX_THREADS`]) fit the address-space limit (`ulimit -v`; Linux only), each
/// counted for `each` bytes and a heap ([`THREAD_HEAP`]) but the calling thread, with `held` bytes of the work on
/// top and what the process maps already. At least 1; `threads` without a limit or where it can't be read. Only
/// a thread count: never the output.
pub fn with_room(threads: usize, each: usize, held: usize) -> usize {
    let threads = threads.clamp(1, MAX_THREADS);
    match free_address_space() {
        Some(free) if threads > 1 => fitting(threads, each, held, free),
        _ => threads,
    }
}

/// The most threads, up to `threads`, whose memory fits in `free` bytes (see [`with_room`]); at least 1.
fn fitting(threads: usize, each: usize, held: usize, free: usize) -> usize {
    let need =
        |t: usize| (t - 1).saturating_mul(THREAD_HEAP).saturating_add(t.saturating_mul(each)).saturating_add(held);
    (2..=threads).rev().find(|&t| need(t) <= free).unwrap_or(1)
}

/// The address space the process may still map: its soft limit less what it maps now. None without a limit, where
/// /proc can't be read, and off Linux.
fn free_address_space() -> Option<usize> {
    if !cfg!(target_os = "linux") {
        return None;
    }
    let limit = limit_in(&std::fs::read_to_string("/proc/self/limits").ok()?)?;
    let size = size_in(&std::fs::read_to_string("/proc/self/status").ok()?)?;
    Some(limit.saturating_sub(size))
}

/// The soft limit of "Max address space" in /proc/self/limits, in bytes; None when it is unlimited.
fn limit_in(limits: &str) -> Option<usize> {
    let line = limits.lines().find_map(|l| l.strip_prefix("Max address space"))?;
    line.split_whitespace().next()?.parse().ok()
}

/// VmSize in /proc/self/status, in bytes.
fn size_in(status: &str) -> Option<usize> {
    let kib: usize = status.lines().find_map(|l| l.strip_prefix("VmSize:"))?.split_whitespace().next()?.parse().ok()?;
    kib.checked_mul(1024)
}

/// Starts `f` on a new thread of scope `s`. None when the system refuses one (thread or process limits);
/// the caller then does the work itself.
pub fn spawn<'scope, T: Send + 'scope>(
    s: &'scope Scope<'scope, '_>,
    f: impl FnOnce() -> T + Send + 'scope,
) -> Option<ScopedJoinHandle<'scope, T>> {
    #[cfg(test)]
    if tests::refuse_spawn() {
        return None;
    }
    std::thread::Builder::new().spawn_scoped(s, f).ok()
}

/// Gives a pool slot back when a helper thread ends, even if its work panicked.
struct Slot<'p>(&'p Pool);

impl Drop for Slot<'_> {
    fn drop(&mut self) {
        self.0.release();
    }
}

/// Takes back the slot a `map` caller lent once its helpers are done, also when a piece panicked.
struct Lend<'p>(&'p Pool, Cell<bool>);

impl Drop for Lend<'_> {
    fn drop(&mut self) {
        if self.1.get() {
            self.0.take_back();
        }
    }
}

impl Pool {
    /// The threads of the pool in all (the caller included).
    pub fn threads(&self) -> usize {
        self.threads
    }

    /// Whether a thread of the pool would sit idle now: a slot is free and no piece of the job's maps waits for
    /// one.
    pub fn spare(&self) -> bool {
        !self.refused.load(Ordering::Relaxed)
            && self.free.load(Ordering::Acquire) > 0
            && self.waiting.load(Ordering::Acquire) == 0
    }
}

/// `f(i)` for every `i` in `0..n`, results in index order. Indices are started in the order given by
/// `order` (all of `0..n`, e.g. the biggest piece first); without a pool, or with nothing free in it, the
/// calling thread does everything. Every free thread joins at the start; later, a pool slot released by
/// another part of the job is picked up at the next piece. A caller with nothing left to start lends its
/// slot to the rest of the job while its helpers finish, and takes a slot back before it goes on, so the
/// job never runs more threads than its pool has.
pub fn map<R: Send>(pool: Option<&Pool>, n: usize, order: Option<&[usize]>, f: impl Fn(usize) -> R + Sync) -> Vec<R> {
    debug_assert!(order.is_none_or(|o| o.len() == n));
    let at = |k: usize| order.map_or(k, |o| o[k]);
    // One thread (as in a browser build): plain sequential work, no thread machinery.
    let pool = match pool {
        Some(p) if n > 1 && p.threads > 1 => p,
        _ => {
            let mut out: Vec<Option<R>> = (0..n).map(|_| None).collect();
            for k in 0..n {
                let i = at(k);
                out[i] = Some(f(i));
            }
            return out.into_iter().map(|r| r.expect("every piece is done")).collect();
        }
    };
    let next = AtomicUsize::new(0);
    let done = AtomicUsize::new(0);
    let results: Vec<Mutex<Option<R>>> = (0..n).map(|_| Mutex::new(None)).collect();
    pool.waiting.fetch_add(n, Ordering::AcqRel);
    let run = |k: usize| {
        pool.waiting.fetch_sub(1, Ordering::AcqRel);
        #[cfg(test)]
        jitter::pause();
        let i = at(k);
        let r = f(i);
        *results[i].lock().unwrap_or_else(|e| e.into_inner()) = Some(r);
        done.fetch_add(1, Ordering::Release);
    };
    let help = || loop {
        let k = next.fetch_add(1, Ordering::Relaxed);
        if k >= n {
            break;
        }
        run(k);
    };
    let lend = Lend(pool, Cell::new(false));
    std::thread::scope(|s| {
        // As many helpers as the pool gives now (the caller takes a piece too). Their slots are all taken
        // before the first helper starts, so a nested map in a helper's piece finds none free: no slot can be
        // lent back to this map while it has pieces left to start, and a map started on the whole pool (the
        // streams of a file) never has more pieces in flight than the pool has threads.
        let mut slots = pool.take_up_to(n - 1);
        while slots > 0 {
            slots -= 1;
            if !pool.start(s, help) {
                // The system refused a thread: the slots not used go back too.
                (0..slots).for_each(|_| pool.release());
                break;
            }
        }
        loop {
            let k = next.fetch_add(1, Ordering::Relaxed);
            if k >= n {
                break;
            }
            // A slot given back since then: someone else can take what is left after this piece.
            if k + 1 < n {
                pool.helper(s, help);
            }
            run(k);
        }
        // Nothing left to start. While the helpers finish their pieces, the caller's slot works elsewhere in
        // the job (the scope waits for them here, and `lend` takes a slot back after it).
        if done.load(Ordering::Acquire) < n {
            lend.1.set(true);
            pool.release();
        }
    });
    drop(lend);
    results
        .into_iter()
        .map(|m| m.into_inner().unwrap_or_else(|e| e.into_inner()).expect("every piece is done"))
        .collect()
}

/// [`map`] with the pieces in flight held to `budget` between them by their `weights` (one piece each, in index
/// order). Pieces start in the order given while those running leave room for the next (one heavier than `budget`
/// starts when nothing else runs). A piece waiting for room holds no thread: a helper with no piece that has room
/// ends, and the calling thread lends its slot while it waits, so the slots of the pieces waiting work for the
/// pieces running (their own maps take them) and the job never runs more threads than its pool has. Every piece is
/// the same call wherever it lands, so the results are the same. Weights that fit in all, or no pool to share:
/// [`map`] as it is.
pub fn map_within<R: Send>(
    pool: Option<&Pool>,
    order: Option<&[usize]>,
    weights: &[usize],
    budget: usize,
    f: impl Fn(usize) -> R + Sync,
) -> Vec<R> {
    let n = weights.len();
    let fits = weights.iter().try_fold(0usize, |sum, &w| sum.checked_add(w).filter(|&s| s <= budget)).is_some();
    let pool = match pool {
        Some(p) if !fits && p.threads > 1 => p,
        _ => return map(pool, n, order, f),
    };
    let at = |k: usize| order.map_or(k, |o| o[k]);
    // The next piece to start, and what the pieces running hold of the budget and how many they are.
    let gate = Mutex::new(Gate { next: 0, held: 0, running: 0 });
    let room = Condvar::new();
    // Room for piece `k` beside `running` pieces that hold `held`.
    let room_for = |k: usize, held: usize, running: usize| {
        k < n && (running == 0 || held.checked_add(weights[at(k)]).is_some_and(|h| h <= budget))
    };
    // The next piece, if it has room: it holds its weight from here until it ends.
    let start = |g: &mut Gate| {
        room_for(g.next, g.held, g.running).then(|| {
            let i = at(g.next);
            g.next += 1;
            g.held += weights[i];
            g.running += 1;
            i
        })
    };
    let results: Vec<Mutex<Option<R>>> = (0..n).map(|_| Mutex::new(None)).collect();
    let run = |i: usize| {
        let _held = Held(&gate, &room, weights[i]);
        let r = f(i);
        *results[i].lock().unwrap_or_else(|e| e.into_inner()) = Some(r);
    };
    let help = || loop {
        // (A statement of its own, so that the lock is let go before the piece runs.)
        let next = start(&mut gate.lock().unwrap_or_else(|e| e.into_inner()));
        let Some(i) = next else { break };
        run(i);
    };
    let lend = Lend(pool, Cell::new(false));
    std::thread::scope(|s| {
        loop {
            let mut g = gate.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(i) = start(&mut g) {
                // A helper for each piece after it that has room now, while slots are free.
                let (mut held, mut more) = (g.held, 0);
                while more + 1 < pool.threads && room_for(g.next + more, held, g.running + more) {
                    held += weights[at(g.next + more)];
                    more += 1;
                }
                drop(g);
                for _ in 0..more {
                    if !pool.helper(s, help) {
                        break;
                    }
                }
                run(i);
            } else if g.next < n {
                // No room: the slot works for the pieces running until one ends and leaves room for the next.
                #[cfg(test)]
                tests::WAITS.set(tests::WAITS.get() + 1);
                pool.release();
                while g.next < n && !room_for(g.next, g.held, g.running) {
                    g = room.wait(g).unwrap_or_else(|e| e.into_inner());
                }
                drop(g);
                pool.take_back();
            } else {
                // Nothing left to start: as `map`'s caller, lend the slot while the helpers finish.
                if g.running > 0 {
                    lend.1.set(true);
                    pool.release();
                }
                break;
            }
        }
    });
    drop(lend);
    results
        .into_iter()
        .map(|m| m.into_inner().unwrap_or_else(|e| e.into_inner()).expect("every piece is done"))
        .collect()
}

/// What `map_within`'s pieces have started: the next to start, what those running hold and how many they are.
struct Gate {
    next: usize,
    held: usize,
    running: usize,
}

/// Gives a piece's weight back to the budget when it ends, even if it panicked.
struct Held<'a>(&'a Mutex<Gate>, &'a Condvar, usize);

impl Drop for Held<'_> {
    fn drop(&mut self) {
        let mut g = self.0.lock().unwrap_or_else(|e| e.into_inner());
        g.held -= self.2;
        g.running -= 1;
        self.1.notify_all();
    }
}

/// Random pauses in the pool, so that tests see many orders of events (tests only; nothing in a release
/// build).
#[cfg(test)]
pub(crate) mod jitter {
    use std::hash::{DefaultHasher, Hash, Hasher};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::Mutex;

    static SEED: AtomicU64 = AtomicU64::new(0);
    static COUNT: AtomicU64 = AtomicU64::new(0);
    static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());

    /// Runs `f` with random pauses in the pool (seed 0: none); one jitter test at a time.
    pub(crate) fn with<R>(seed: u64, f: impl FnOnce() -> R) -> R {
        let _one = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
        struct Off;
        impl Drop for Off {
            fn drop(&mut self) {
                SEED.store(0, Ordering::SeqCst);
            }
        }
        let _off = Off;
        SEED.store(seed, Ordering::SeqCst);
        f()
    }

    /// With a seed set: a pause of 0 to 200 us, drawn from the seed, the thread and a counter.
    pub(super) fn pause() {
        let seed = SEED.load(Ordering::Relaxed);
        if seed == 0 {
            return;
        }
        let mut h = DefaultHasher::new();
        std::thread::current().id().hash(&mut h);
        let mut x = seed ^ h.finish() ^ COUNT.fetch_add(1, Ordering::Relaxed).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        for _ in 0..2 {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
        }
        std::thread::sleep(std::time::Duration::from_micros(x % 201));
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::cell::Cell;

    thread_local! {
        /// Threads this thread may still start before `spawn` acts as if the system refused (tests only).
        static SPAWNS_LEFT: Cell<usize> = const { Cell::new(usize::MAX) };
        /// The times a `map_within` called on this thread waited for room (tests only).
        pub(crate) static WAITS: Cell<usize> = const { Cell::new(0) };
    }

    /// Counts a helper thread alive while it lives (tests only).
    pub(super) struct Live<'a>(&'a AtomicUsize);

    impl<'a> Live<'a> {
        pub(super) fn new(live: &'a AtomicUsize) -> Live<'a> {
            live.fetch_add(1, Ordering::SeqCst);
            Live(live)
        }
    }

    impl Drop for Live<'_> {
        fn drop(&mut self) {
            self.0.fetch_sub(1, Ordering::SeqCst);
        }
    }

    /// While it lives, `spawn` called from this thread succeeds `n` more times, then fails like a system at
    /// its thread limit.
    pub(crate) struct RefuseSpawns;

    impl RefuseSpawns {
        pub(crate) fn after(n: usize) -> RefuseSpawns {
            SPAWNS_LEFT.with(|c| c.set(n));
            RefuseSpawns
        }
    }

    impl Drop for RefuseSpawns {
        fn drop(&mut self) {
            SPAWNS_LEFT.with(|c| c.set(usize::MAX));
        }
    }

    pub(super) fn refuse_spawn() -> bool {
        SPAWNS_LEFT.with(|c| match c.get() {
            0 => true,
            usize::MAX => false,
            n => {
                c.set(n - 1);
                false
            }
        })
    }

    #[test]
    fn a_refused_thread_is_no_loss() {
        let want: Vec<usize> = (0..60).map(|i| (0..5).map(|j| i * 10 + j).sum()).collect();
        for allowed in [0usize, 1, 2] {
            let _refuse = RefuseSpawns::after(allowed);
            // Flat work: only this thread asks for helpers, and with three slots and fewer threads allowed one
            // of its asks is refused for certain, whatever the timing.
            let pool = Pool::new(4);
            let got = map(Some(&pool), 60, None, |i| (0..5).map(|j| i * 10 + j).sum::<usize>());
            assert_eq!(got, want, "{allowed} threads allowed");
            // Every slot is back; the refusal stops further tries for the job.
            assert_eq!(pool.free.load(Ordering::SeqCst), 3);
            assert!(pool.refused.load(Ordering::SeqCst), "{allowed} threads allowed");
            // Nested work: the helpers ask for threads too (the hook counts this thread's asks only), so
            // whether a refusal gets recorded depends on timing; the results and the slots don't.
            let pool = Pool::new(4);
            let got = map(Some(&pool), 60, None, |i| map(Some(&pool), 5, None, |j| i * 10 + j).iter().sum::<usize>());
            assert_eq!(got, want, "{allowed} threads allowed, nested");
            assert_eq!(pool.free.load(Ordering::SeqCst), 3);
        }
        // The same through the scope: a refused spawn returns None, and the scope still ends.
        let _refuse = RefuseSpawns::after(0);
        std::thread::scope(|s| assert!(spawn(s, || 1).is_none()));
    }

    #[test]
    fn a_pool_never_has_more_than_max_threads() {
        assert_eq!(Pool::new(usize::MAX).threads, MAX_THREADS);
        assert_eq!(Pool::new(MAX_THREADS + 1).free.load(Ordering::SeqCst), MAX_THREADS - 1);
        assert_eq!(Pool::new(0).threads, 1);
        assert_eq!(Pool::new(5).threads, 5);
    }

    #[test]
    fn every_free_thread_joins_at_the_start() {
        // Each piece waits until 4 run at once (or 5 s): with 3 free slots, all 4 must start together.
        let pool = Pool::new(4);
        let running = Mutex::new((0usize, 0usize));
        let all_in = Condvar::new();
        map(Some(&pool), 4, None, |_| {
            let mut g = running.lock().unwrap();
            g.0 += 1;
            g.1 = g.1.max(g.0);
            all_in.notify_all();
            let (mut g, _) = all_in.wait_timeout_while(g, std::time::Duration::from_secs(5), |g| g.0 < 4).unwrap();
            g.0 -= 1;
        });
        assert_eq!(running.lock().unwrap().1, 4);
        assert_eq!(pool.free.load(Ordering::SeqCst), 3);
    }

    #[test]
    fn the_default_is_every_core_within_the_limit() {
        assert_eq!(threads_for(Some(4)), 4);
        assert_eq!(threads_for(Some(DEFAULT_MAX)), DEFAULT_MAX);
        assert_eq!(threads_for(Some(DEFAULT_MAX + 1)), DEFAULT_MAX);
        assert_eq!(threads_for(Some(1024)), DEFAULT_MAX);
        // The owner's cap until more cores are measured (bench/security.py repeats it).
        assert_eq!(threads_for(Some(1024)), 8);
        assert_eq!(threads_for(None), 1);
        assert_eq!(threads_for(Some(0)), 1);
        // On this machine: every core it offers, at most 8, which the options accept; a count given can be
        // more, up to MAX_THREADS.
        let cores = std::thread::available_parallelism().map_or(1, |n| n.get());
        assert_eq!(default_threads(), cores.min(DEFAULT_MAX));
        assert!(crate::Options::new().threads(default_threads()).check().is_ok());
        assert!(crate::Options::new().threads(crate::api::MAX_THREADS).check().is_ok());
    }

    #[test]
    fn map_keeps_order_with_any_thread_count() {
        let want: Vec<u64> = (0..200u64).map(|i| i * i + 7).collect();
        for threads in [1, 2, 3, 8] {
            let pool = Pool::new(threads);
            let order: Vec<usize> = (0..200).rev().collect();
            let got = map(Some(&pool), 200, Some(&order), |i| (i as u64) * (i as u64) + 7);
            assert_eq!(got, want);
            assert_eq!(map(Some(&pool), 200, None, |i| (i as u64) * (i as u64) + 7), want);
            // Every slot is back after the work.
            assert_eq!(pool.free.load(Ordering::SeqCst), threads - 1);
        }
        assert_eq!(map(None, 3, None, |i| i), vec![0, 1, 2]);
        assert!(map(None, 0, None, |i| i).is_empty());
    }

    #[test]
    fn a_spare_thread_is_a_free_slot_no_piece_waits_for() {
        assert!(!Pool::new(1).spare());
        let pool = Pool::new(2);
        assert!(pool.spare());
        // With the free slot taken the caller runs every piece in order, and the later ones wait.
        assert!(pool.take());
        let waiting = map(Some(&pool), 8, None, |_| pool.waiting.load(Ordering::SeqCst));
        assert_eq!(waiting, [7, 6, 5, 4, 3, 2, 1, 0]);
        pool.give();
        // A free slot is spare only while no piece waits for it.
        pool.waiting.fetch_add(1, Ordering::SeqCst);
        assert!(!pool.spare());
        pool.waiting.fetch_sub(1, Ordering::SeqCst);
        assert!(pool.spare());
        // Nested maps on both threads leave nothing counted.
        map(Some(&pool), 8, None, |_| map(Some(&pool), 3, None, |j| j));
        assert_eq!(pool.waiting.load(Ordering::SeqCst), 0);
        assert!(pool.spare());
    }

    #[test]
    fn nested_maps_share_the_pool() {
        let pool = Pool::new(3);
        let got = map(Some(&pool), 5, None, |i| map(Some(&pool), 4, None, |j| i * 10 + j).iter().sum::<usize>());
        assert_eq!(got, (0..5).map(|i| (0..4).map(|j| i * 10 + j).sum::<usize>()).collect::<Vec<_>>());
        assert_eq!(pool.free.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn a_panic_gives_the_slot_back() {
        let pool = Pool::new(2);
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            map(Some(&pool), 10, None, |i| {
                if i == 7 {
                    panic!("test panic");
                }
                i
            })
        }));
        assert!(r.is_err());
        assert_eq!(pool.free.load(Ordering::SeqCst), 1);
    }

    /// Every slot is back in the pool and nobody waits for one.
    fn all_back(pool: &Pool) {
        assert_eq!(pool.free.load(Ordering::SeqCst), pool.threads - 1);
        assert_eq!(*pool.lent.lock().unwrap(), (0, 0));
    }

    /// `f`, counted as running while it runs; the most at once goes to `most`.
    fn counted<R>(now: &AtomicUsize, most: &AtomicUsize, f: impl FnOnce() -> R) -> R {
        most.fetch_max(now.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
        let r = f();
        now.fetch_sub(1, Ordering::SeqCst);
        r
    }

    #[test]
    fn nested_maps_never_run_more_than_the_pool() {
        let leaf = |i: usize, j: usize, k: usize| i * 100 + j * 10 + k;
        let want: Vec<usize> =
            (0..8).map(|i| (0..4).map(|j| (0..3).map(|k| leaf(i, j, k)).sum::<usize>()).sum()).collect();
        // Later outer pieces take longer, so free slots appear while nested maps still run: callers lend, and
        // some find every slot taken when they want theirs back.
        for threads in [1, 2, 3, 4, 5, 6, 8] {
            for seed in 1..=8 {
                let pool = Pool::new(threads);
                let (now, most) = (AtomicUsize::new(0), AtomicUsize::new(0));
                let got = jitter::with(seed, || {
                    map(Some(&pool), 8, None, |i| {
                        map(Some(&pool), 4, None, |j| {
                            map(Some(&pool), 3, None, |k| {
                                counted(&now, &most, || {
                                    std::thread::sleep(std::time::Duration::from_micros(25 * (i as u64 + 1)));
                                    leaf(i, j, k)
                                })
                            })
                            .iter()
                            .sum::<usize>()
                        })
                        .iter()
                        .sum::<usize>()
                    })
                });
                assert_eq!(got, want, "{threads} threads, seed {seed}");
                let most = most.load(Ordering::SeqCst);
                assert!(most <= threads, "{most} leaf pieces at once, {threads} threads, seed {seed}");
                all_back(&pool);
            }
        }
    }

    #[test]
    fn outer_pieces_in_flight_never_exceed_the_pool() {
        // A slot lent by a caller inside an outer piece never starts another outer piece: the outer map took
        // every free slot at its start, so a slot is free only once no outer piece is left to start. (Each
        // nested map is a quick piece and a slow one, so its caller often lends while its helper works.)
        for threads in [2, 3, 4, 6, 8] {
            for seed in 1..=8 {
                let pool = Pool::new(threads);
                let (now, most) = (AtomicUsize::new(0), AtomicUsize::new(0));
                let got = jitter::with(seed, || {
                    map(Some(&pool), 60, None, |i| {
                        counted(&now, &most, || {
                            map(Some(&pool), 2, None, |j| {
                                std::thread::sleep(std::time::Duration::from_micros(200 * j as u64));
                                i * (j + 1)
                            })
                            .iter()
                            .sum::<usize>()
                        })
                    })
                });
                assert_eq!(got, (0..60).map(|i| i * 3).collect::<Vec<_>>());
                let most = most.load(Ordering::SeqCst);
                assert!(most <= threads, "{most} outer pieces at once, {threads} threads, seed {seed}");
                all_back(&pool);
            }
        }
    }

    #[test]
    fn a_lent_slot_never_starts_another_piece_of_the_same_map() {
        // A helper can start its first piece while the outer map is still starting the others. Had its nested
        // map found a slot free then, it could lend it at its end and the outer map start another of its own
        // pieces on it; but the outer map takes the slots of all its helpers before the first one starts.
        for threads in [3, 4, 8] {
            for seed in 1..=40 {
                let pool = Pool::new(threads);
                let (now, most) = (AtomicUsize::new(0), AtomicUsize::new(0));
                let got = jitter::with(seed, || {
                    map(Some(&pool), 40, None, |i| {
                        counted(&now, &most, || {
                            map(Some(&pool), 2, None, |j| {
                                std::thread::sleep(std::time::Duration::from_micros(100 * j as u64));
                                i + j
                            })
                            .iter()
                            .sum::<usize>()
                        })
                    })
                });
                assert_eq!(got, (0..40).map(|i| 2 * i + 1).collect::<Vec<_>>());
                let most = most.load(Ordering::SeqCst);
                assert!(most <= threads, "{most} outer pieces at once, {threads} threads, seed {seed}");
                all_back(&pool);
            }
        }
    }

    #[test]
    fn a_lender_is_first_in_line() {
        let pool = Pool::new(2);
        assert!(pool.take());
        let back = Arc::new(AtomicBool::new(false));
        let (p, b) = (pool.clone(), back.clone());
        std::thread::spawn(move || {
            p.take_back();
            b.store(true, Ordering::SeqCst);
        });
        let t0 = std::time::Instant::now();
        while pool.lent.lock().unwrap().0 != 1 {
            assert!(t0.elapsed().as_secs() < 10, "the lender never waited");
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        // The slot given back goes to the waiting lender, not to the pool.
        pool.release();
        while !back.load(Ordering::SeqCst) {
            assert!(t0.elapsed().as_secs() < 10, "the lender never got the slot");
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        assert_eq!(pool.free.load(Ordering::SeqCst), 0);
        assert_eq!(*pool.lent.lock().unwrap(), (0, 0));
    }

    #[test]
    fn a_panic_under_a_lent_slot_gives_every_slot_back() {
        for threads in [2, 3, 4] {
            for seed in 1..=4 {
                let pool = Pool::new(threads);
                let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    jitter::with(seed, || {
                        map(Some(&pool), 6, None, |i| {
                            map(Some(&pool), 5, None, |j| {
                                // The slow piece panics, mostly on a helper after its caller has lent its slot.
                                if i == 3 && j == 0 {
                                    std::thread::sleep(std::time::Duration::from_millis(2));
                                    panic!("test panic");
                                }
                                i + j
                            })
                            .len()
                        })
                    })
                }));
                assert!(r.is_err());
                all_back(&pool);
            }
        }
    }

    #[test]
    fn a_refused_thread_under_nested_maps_is_no_loss() {
        let leaf = |i: usize, j: usize, k: usize| i * 100 + j * 10 + k;
        let want: Vec<usize> =
            (0..12).map(|i| (0..5).map(|j| (0..3).map(|k| leaf(i, j, k)).sum::<usize>()).sum()).collect();
        for allowed in [0, 1, 2] {
            for seed in 1..=4 {
                let _refuse = RefuseSpawns::after(allowed);
                let pool = Pool::new(4);
                let got = jitter::with(seed, || {
                    map(Some(&pool), 12, None, |i| {
                        map(Some(&pool), 5, None, |j| {
                            map(Some(&pool), 3, None, |k| leaf(i, j, k)).iter().sum::<usize>()
                        })
                        .iter()
                        .sum::<usize>()
                    })
                });
                assert_eq!(got, want, "{allowed} threads allowed, seed {seed}");
                all_back(&pool);
            }
        }
    }

    #[test]
    fn pieces_in_flight_weigh_at_most_the_budget() {
        // Weights of every size, some over the budget; the order given starts the heaviest first.
        let weights: Vec<usize> = (0..40).map(|i| [0, 3, 10, 25, 1, 7][i % 6] * (1 + i % 5)).collect();
        let mut order: Vec<usize> = (0..40).collect();
        order.sort_by_key(|&i| (std::cmp::Reverse(weights[i]), i));
        let want: Vec<usize> = (0..40).map(|i| i * 3 + 1).collect();
        for threads in [1, 2, 4, 8] {
            for budget in [0, 5, 30, 100, usize::MAX] {
                for seed in [0, 3] {
                    let pool = Pool::new(threads);
                    let (now, most) = (AtomicUsize::new(0), AtomicUsize::new(0));
                    let got = jitter::with(seed, || {
                        map_within(Some(&pool), Some(&order), &weights, budget, |i| {
                            most.fetch_max(now.fetch_add(weights[i], Ordering::SeqCst) + weights[i], Ordering::SeqCst);
                            std::thread::yield_now();
                            now.fetch_sub(weights[i], Ordering::SeqCst);
                            i * 3 + 1
                        })
                    });
                    assert_eq!(got, want, "{threads} threads, budget {budget}");
                    let heaviest = *weights.iter().max().unwrap();
                    if threads > 1 {
                        assert!(most.into_inner() <= budget.max(heaviest), "{threads} threads, budget {budget}");
                    }
                    all_back(&pool);
                }
            }
        }
    }

    #[test]
    fn a_piece_waiting_for_room_holds_no_thread() {
        // One piece at a time: no helper starts, so no thread waits and every slot stays free for the piece
        // running.
        for threads in [2, 4, 8] {
            let pool = Pool::new(threads);
            let most = AtomicUsize::new(0);
            let got = map_within(Some(&pool), None, &[5; 6], 5, |i| {
                most.fetch_max(pool.live.load(Ordering::SeqCst), Ordering::SeqCst);
                i
            });
            assert_eq!(got, (0..6).collect::<Vec<_>>());
            assert_eq!(most.into_inner(), 0, "{threads} threads");
            all_back(&pool);
        }
    }

    #[test]
    fn the_slots_of_the_pieces_waiting_work_for_those_running() {
        // A light piece, then two heavy ones that don't fit together. A helper starts the first heavy piece while
        // the caller ends the light one; the caller then waits for room, and its slot goes to the heavy piece's
        // own map, which so runs on every thread of the pool.
        for threads in [2, 3, 4] {
            for seed in [0, 5] {
                let pool = Pool::new(threads);
                let (now, most) = (AtomicUsize::new(0), AtomicUsize::new(0));
                WAITS.set(0);
                let got = jitter::with(seed, || {
                    map_within(Some(&pool), None, &[2, 8, 8], 10, |i| {
                        if i == 0 {
                            std::thread::sleep(std::time::Duration::from_millis(2));
                            return 0;
                        }
                        let leaves = map(Some(&pool), 60, None, |j| {
                            counted(&now, &most, || {
                                std::thread::sleep(std::time::Duration::from_millis(2));
                                j
                            })
                        });
                        leaves.iter().sum::<usize>() + i
                    })
                });
                assert_eq!(got, vec![0, 1771, 1772], "{threads} threads, seed {seed}");
                assert!(WAITS.get() > 0, "{threads} threads, seed {seed}");
                assert_eq!(most.into_inner(), threads, "{threads} threads, seed {seed}");
                all_back(&pool);
            }
        }
    }

    #[test]
    fn a_piece_starts_when_room_frees_not_when_the_slowest_before_it_ends() {
        // Three pieces, two of which fit: the third starts once the quick second one ends, while the slow first
        // one still runs (in runs cut by the weights it would wait for the first). The first ends once it has seen
        // the third start, or after 10 s.
        for threads in [2, 3, 4] {
            let pool = Pool::new(threads);
            let third = AtomicBool::new(false);
            let got = map_within(Some(&pool), None, &[5, 5, 5], 10, |i| match i {
                0 => {
                    let t0 = std::time::Instant::now();
                    while !third.load(Ordering::SeqCst) && t0.elapsed().as_secs() < 10 {
                        std::thread::sleep(std::time::Duration::from_millis(1));
                    }
                    third.load(Ordering::SeqCst)
                }
                2 => {
                    third.store(true, Ordering::SeqCst);
                    true
                }
                _ => true,
            });
            assert_eq!(got, vec![true; 3], "{threads} threads");
            all_back(&pool);
        }
    }

    #[test]
    fn a_panic_under_the_budget_gives_the_room_and_the_slots_back() {
        // The panicking piece's room comes back (else the pieces after it would wait for it for ever).
        let pool = Pool::new(4);
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            map_within(Some(&pool), None, &[3; 12], 6, |i| {
                if i == 5 {
                    panic!("test panic");
                }
                i
            })
        }));
        assert!(r.is_err());
        all_back(&pool);
    }

    #[test]
    fn the_threads_that_fit_an_address_space_limit() {
        const MIB: usize = 1 << 20;
        // A 512 MB limit (`prlimit --as=512000000`) with 21 MiB mapped, 64 MiB a thread, three copies of a 64 MiB
        // budget and a small file: 2 threads with glibc's heaps (64-bit Linux), 4 without.
        let glibc = cfg!(all(target_os = "linux", target_env = "gnu", target_pointer_width = "64"));
        let heap = if glibc { 64 * MIB } else { 0 };
        let free = 512_000_000 - 21 * MIB;
        assert_eq!(fitting(8, 64 * MIB, 192 * MIB, free), if glibc { 2 } else { 4 });
        // Nothing fits: still the calling thread. Room for all: as many as asked.
        assert_eq!(fitting(8, 64 * MIB, usize::MAX, free), 1);
        assert_eq!(fitting(8, usize::MAX, 0, free), 1);
        assert_eq!(fitting(8, 0, 0, usize::MAX), 8);
        assert_eq!(fitting(8, 64 * MIB, 192 * MIB, 2000 * MIB), 8);
        // Exactly at the edge.
        let need = |t: usize| (t - 1) * heap + t * 64 * MIB + 192 * MIB;
        assert_eq!(fitting(8, 64 * MIB, 192 * MIB, need(5)), 5);
        assert_eq!(fitting(8, 64 * MIB, 192 * MIB, need(5) - 1), 4);
        assert_eq!(with_room(1, usize::MAX, usize::MAX), 1);
        assert_eq!(with_room(0, usize::MAX, usize::MAX), 1);
        assert!(with_room(1000, 0, 0) <= MAX_THREADS);
        // /proc's formats (Linux 6), the soft limit first.
        let limits = "Limit                     Soft Limit           Hard Limit           Units     \n\
                      Max stack size            8388608              unlimited            bytes     \n\
                      Max address space         512000000            unlimited            bytes     \n";
        assert_eq!(limit_in(limits), Some(512_000_000));
        assert_eq!(limit_in(&limits.replace("512000000 ", "unlimited ")), None);
        assert_eq!(limit_in("Max stack size 8388608 unlimited bytes\n"), None);
        assert_eq!(size_in("Name:\tgpress\nVmPeak:\t   12000 kB\nVmSize:\t    3556 kB\n"), Some(3556 * 1024));
        assert_eq!(size_in("Name:\tgpress\n"), None);
    }
}
