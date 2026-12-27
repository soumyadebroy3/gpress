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
    /// Fitted to an address-space limit: a helper waiting in its own map keeps its slot (see [`Pool::fitted`]).
    keep: bool,
    /// Helper threads alive now (tests only).
    #[cfg(test)]
    live: AtomicUsize,
}

impl Pool {
    /// A pool for `threads` threads in all (at least 1: the caller, at most [`MAX_THREADS`]).
    pub fn new(threads: usize) -> Arc<Pool> {
        Pool::build(threads, false)
    }

    /// A pool for as many of `threads` as fit the address-space limit ([`with_room`]). Under a limit a helper waiting
    /// in its own map keeps its slot, so no more helper threads are alive than the pool has threads, each with the
    /// heap `with_room` counts (but for a moment: a helper gives its slot back before its thread exits and glibc
    /// takes its heap back, and a heap a helper started then maps stays mapped, `SECURITY.md`); without one it lends
    /// its slot as the calling thread does ([`map`]), so more can be alive, though never more computing.
    pub fn fitted(threads: usize, each: usize, held: usize) -> Arc<Pool> {
        Pool::build(with_room(threads, each, held), address_space_limit().is_some())
    }

    fn build(threads: usize, keep: bool) -> Arc<Pool> {
        let threads = threads.clamp(1, MAX_THREADS);
        Arc::new(Pool {
            free: AtomicUsize::new(threads - 1),
            threads,
            refused: AtomicBool::new(false),
            waiting: AtomicUsize::new(0),
            lent: Mutex::new((0, 0)),
            back: Condvar::new(),
            keep,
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
            HELPER.set(true);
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
/// counted for `each` bytes and a heap ([`THREAD_HEAP`]), with `held` bytes of the work on top and what the process
/// maps already. A heap for each thread: the calling thread lends its slot while its helpers finish, so as many
/// helpers as threads can be alive, and no more in a pool fitted to the limit, where a helper keeps its slot
/// ([`Pool::fitted`], but for the moment one ends). At least 1; `threads` without a limit or where it can't be read.
/// Only a thread count: never the output.
pub fn with_room(threads: usize, each: usize, held: usize) -> usize {
    let threads = threads.clamp(1, MAX_THREADS);
    match free_address_space() {
        Some(free) if threads > 1 => fitting(threads, each, held, free),
        _ => threads,
    }
}

/// The most threads, up to `threads`, whose memory fits in `free` bytes (see [`with_room`]); at least 1.
fn fitting(threads: usize, each: usize, held: usize, free: usize) -> usize {
    let need = |t: usize| t.saturating_mul(THREAD_HEAP.saturating_add(each)).saturating_add(held);
    (2..=threads).rev().find(|&t| need(t) <= free).unwrap_or(1)
}

/// The address space the process may still map: its soft limit less what it maps now. None without a limit, where
/// /proc can't be read, and off Linux.
fn free_address_space() -> Option<usize> {
    let limit = address_space_limit()?;
    let size = size_in(&std::fs::read_to_string("/proc/self/status").ok()?)?;
    Some(limit.saturating_sub(size))
}

/// The process's address-space limit (soft). None without one, where /proc can't be read, and off Linux.
fn address_space_limit() -> Option<usize> {
    if !cfg!(target_os = "linux") {
        return None;
    }
    limit_in(&std::fs::read_to_string("/proc/self/limits").ok()?)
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

thread_local! {
    /// Set on a pool's helper threads, which keep their slot in a pool fitted to a limit ([`Pool::fitted`]).
    static HELPER: Cell<bool> = const { Cell::new(false) };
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

/// `f(i)` for every `i` in `0..n`, results in index order. Indices are started in the order given by `order` (all
/// of `0..n`, e.g. the biggest piece first); without a pool, or with nothing free in it, the calling thread does
/// everything. Every free thread joins at the start; later, a pool slot released by another part of the job is
/// picked up at the next piece. A thread with nothing left to start lends its slot to the rest of the job while its
/// helpers finish and takes one back before it goes on, so the job never runs more threads than its pool has. In a
/// pool fitted to an address-space limit only a thread that is no pool's helper (the job's calling thread) lends: a
/// helper waiting here keeps its slot, so no more helper threads are alive than the pool has threads either
/// ([`Pool::fitted`], but for the moment one ends).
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
        // streams of a file whose weights fit; `map_within` counts its own) never has more pieces in flight than
        // the pool has threads.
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
        // Nothing left to start. While the helpers finish their pieces, this thread's slot works elsewhere in the job
        // (the scope waits for them here, and `lend` takes a slot back after it); a helper's stays under a limit.
        if done.load(Ordering::Acquire) < n && !(pool.keep && HELPER.get()) {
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
/// order), and to the pool's threads in number. Pieces start in the order given while those running leave room for
/// the next (one heavier than `budget` starts when nothing else runs): a thread that starts one also starts a helper,
/// while slots are free, for each piece after it that has room, and a thread that ends one goes on to the next if it
/// has room, else ends (the thread that ends the last one running always finds room). The calling thread, once no
/// piece has room for it, lends its slot until the pieces are done (as in [`map`], in a pool fitted to a limit a
/// helper keeps it), so the slots of the pieces waiting work for the pieces running (their own maps take them) and
/// the job never runs more threads than its pool has. Every piece is
/// the same call wherever it lands, so the results are the same. Weights that fit, or no pool to share: [`map`].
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
    let within = Within {
        pool,
        order,
        weights,
        budget,
        f,
        gate: Mutex::new(Gate { next: 0, held: 0, running: 0 }),
        results: (0..n).map(|_| Mutex::new(None)).collect(),
    };
    let lend = Lend(pool, Cell::new(false));
    std::thread::scope(|s| {
        within.help(s);
        // No piece with room is left for this thread: lend its slot while the others finish (and start the rest).
        let g = within.gate.lock().unwrap_or_else(|e| e.into_inner());
        if (g.next < n || g.running > 0) && !(pool.keep && HELPER.get()) {
            lend.1.set(true);
            pool.release();
        }
    });
    drop(lend);
    within
        .results
        .into_iter()
        .map(|m| m.into_inner().unwrap_or_else(|e| e.into_inner()).expect("every piece is done"))
        .collect()
}

/// What `map_within` shares between its threads.
struct Within<'a, R, F> {
    pool: &'a Pool,
    order: Option<&'a [usize]>,
    weights: &'a [usize],
    budget: usize,
    f: F,
    gate: Mutex<Gate>,
    results: Vec<Mutex<Option<R>>>,
}

impl<R: Send, F: Fn(usize) -> R + Sync> Within<'_, R, F> {
    fn at(&self, k: usize) -> usize {
        self.order.map_or(k, |o| o[k])
    }

    /// Room for piece `k` beside `running` pieces that hold `held`.
    fn room_for(&self, k: usize, held: usize, running: usize) -> bool {
        k < self.weights.len()
            && running < self.pool.threads
            && (running == 0 || held.checked_add(self.weights[self.at(k)]).is_some_and(|h| h <= self.budget))
    }

    /// Runs the next piece while it has room, starting a helper for each piece after it that has room now.
    fn help<'s>(&'s self, s: &'s Scope<'s, '_>) {
        loop {
            let (i, more) = {
                let mut g = self.gate.lock().unwrap_or_else(|e| e.into_inner());
                if !self.room_for(g.next, g.held, g.running) {
                    return;
                }
                let i = self.at(g.next);
                g.next += 1;
                g.held += self.weights[i];
                g.running += 1;
                let (mut held, mut more) = (g.held, 0);
                while self.room_for(g.next + more, held, g.running + more) {
                    held += self.weights[self.at(g.next + more)];
                    more += 1;
                }
                (i, more)
            };
            // The piece holds its weight from its start until it ends, also if it panics.
            let _held = Held(&self.gate, self.weights[i]);
            for _ in 0..more {
                if !self.pool.helper(s, move || self.help(s)) {
                    break;
                }
            }
            let r = (self.f)(i);
            *self.results[i].lock().unwrap_or_else(|e| e.into_inner()) = Some(r);
        }
    }
}

/// What `map_within`'s pieces have started: the next to start, what those running hold and how many they are.
struct Gate {
    next: usize,
    held: usize,
    running: usize,
}

/// Gives a piece's weight back to the budget when it ends, even if it panicked.
struct Held<'a>(&'a Mutex<Gate>, usize);

impl Drop for Held<'_> {
    fn drop(&mut self) {
        let mut g = self.0.lock().unwrap_or_else(|e| e.into_inner());
        g.held -= self.1;
        g.running -= 1;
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
    fn pieces_one_at_a_time_start_no_helper() {
        // Pieces that each fill the budget run on the calling thread: not one thread is asked for (a spawn would
        // be refused and recorded), so every slot stays free for the piece running.
        for threads in [2, 4, 8] {
            let _refuse = RefuseSpawns::after(0);
            let pool = Pool::new(threads);
            let got = map_within(Some(&pool), None, &[5; 6], 5, |i| i);
            assert_eq!(got, (0..6).collect::<Vec<_>>());
            assert!(!pool.refused.load(Ordering::SeqCst), "{threads} threads");
            all_back(&pool);
        }
    }

    /// Waits, up to 10 s, until `done` says so.
    fn until(done: impl Fn() -> bool) -> bool {
        let t0 = std::time::Instant::now();
        while !done() && t0.elapsed().as_secs() < 10 {
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        done()
    }

    #[test]
    fn a_helper_with_no_piece_that_has_room_ends() {
        // A heavy piece, a light one beside it on a helper, then a heavy one with no room: the helper ends.
        for threads in [2, 4] {
            let pool = Pool::new(threads);
            let light = AtomicBool::new(false);
            let got = map_within(Some(&pool), None, &[8, 2, 8], 10, |i| match i {
                0 => until(|| light.load(Ordering::SeqCst) && pool.live.load(Ordering::SeqCst) == 0),
                1 => {
                    light.store(true, Ordering::SeqCst);
                    true
                }
                _ => true,
            });
            assert_eq!(got, vec![true; 3], "{threads} threads");
            all_back(&pool);
        }
    }

    #[test]
    fn the_slots_of_the_pieces_waiting_work_for_those_running() {
        // A light piece, then two heavy ones that don't fit together. A helper starts the first heavy piece while
        // the caller runs the light one; the caller then finds no room and lends its slot, which goes to the heavy
        // piece's own map: that one so runs on every thread of the pool. (Its leaves pause until it does.)
        for threads in [2, 3, 4] {
            for seed in [0, 5] {
                let pool = Pool::new(threads);
                let (now, most) = (AtomicUsize::new(0), AtomicUsize::new(0));
                let started = AtomicBool::new(false);
                let got = jitter::with(seed, || {
                    map_within(Some(&pool), None, &[2, 8, 8], 10, |i| match i {
                        0 => usize::from(until(|| started.load(Ordering::SeqCst))),
                        1 => {
                            started.store(true, Ordering::SeqCst);
                            let leaves = map(Some(&pool), 2000, None, |j| {
                                counted(&now, &most, || {
                                    if most.load(Ordering::SeqCst) < threads {
                                        std::thread::sleep(std::time::Duration::from_millis(2));
                                    }
                                    j
                                })
                            });
                            leaves.len()
                        }
                        _ => 2,
                    })
                });
                assert_eq!(got, vec![1, 2000, 2], "{threads} threads, seed {seed}");
                assert_eq!(most.into_inner(), threads, "{threads} threads, seed {seed}");
                all_back(&pool);
            }
        }
    }

    #[test]
    fn a_piece_with_room_starts_while_the_threads_run_others() {
        // Two pieces of 6 fill the budget of 12; the second ends at once, and the helper that ran it starts the
        // third, which leaves room for the fourth: a new helper starts that one while the first and third still
        // run (they wait for it, up to 10 s).
        for threads in [3, 4, 8] {
            let pool = Pool::new(threads);
            let fourth = AtomicBool::new(false);
            let got = map_within(Some(&pool), None, &[6, 6, 2, 2, 2], 12, |i| match i {
                0 | 2 => until(|| fourth.load(Ordering::SeqCst)),
                3 => {
                    fourth.store(true, Ordering::SeqCst);
                    true
                }
                _ => true,
            });
            assert_eq!(got, vec![true; 5], "{threads} threads");
            all_back(&pool);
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
                0 => until(|| third.load(Ordering::SeqCst)),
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
    fn pieces_in_flight_never_exceed_the_pool_under_the_budget() {
        // As `a_lent_slot_never_starts_another_piece_of_the_same_map`, with weights that leave room for more pieces
        // than threads while some pieces wait: a slot lent inside a piece, or by the caller, never makes more pieces
        // run at once than the pool has threads.
        let weights: Vec<usize> = (0..40).map(|i| if i % 5 == 0 { 5 } else { 1 }).collect();
        for threads in [2, 3, 4, 8] {
            for seed in 1..=40 {
                let pool = Pool::new(threads);
                let (now, most) = (AtomicUsize::new(0), AtomicUsize::new(0));
                let got = jitter::with(seed, || {
                    map_within(Some(&pool), None, &weights, 9, |i| {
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
                assert!(most <= threads, "{most} pieces at once, {threads} threads, seed {seed}");
                all_back(&pool);
            }
        }
    }

    #[test]
    fn a_slot_lent_inside_a_piece_starts_no_piece_beyond_the_pool() {
        // The first piece lends its slot, as a map inside it does while its helpers finish. The helper that then
        // starts the third piece starts no other beside it while the first is in flight (it waits 100 ms for one),
        // although the budget has room for more: no more pieces are in flight than the pool has threads.
        let pool = Pool::new(2);
        let (now, most) = (AtomicUsize::new(0), AtomicUsize::new(0));
        let (lent, third, done) = (AtomicBool::new(false), AtomicBool::new(false), AtomicBool::new(false));
        let got = map_within(Some(&pool), None, &[1; 6], 5, |i| {
            counted(&now, &most, || match i {
                0 => {
                    pool.release();
                    lent.store(true, Ordering::SeqCst);
                    until(|| third.load(Ordering::SeqCst));
                    std::thread::sleep(std::time::Duration::from_millis(100));
                    done.store(true, Ordering::SeqCst);
                    pool.take_back();
                    i
                }
                1 => {
                    until(|| lent.load(Ordering::SeqCst));
                    i
                }
                2 => {
                    third.store(true, Ordering::SeqCst);
                    until(|| done.load(Ordering::SeqCst));
                    i
                }
                _ => i,
            })
        });
        assert_eq!(got, (0..6).collect::<Vec<_>>());
        assert_eq!(most.into_inner(), 2);
        all_back(&pool);
    }

    #[test]
    fn a_panic_under_the_budget_gives_the_slots_back() {
        // The heavy piece panics on a helper while the caller runs the light one: the panic reaches the caller,
        // whether or not the last piece found room after it, and every slot comes back.
        for threads in [2, 4] {
            let pool = Pool::new(threads);
            let started = AtomicBool::new(false);
            let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                map_within(Some(&pool), None, &[2, 8, 8], 10, |i| {
                    if i == 0 {
                        until(|| started.load(Ordering::SeqCst));
                    }
                    if i == 1 {
                        started.store(true, Ordering::SeqCst);
                        panic!("test panic");
                    }
                    i
                })
            }));
            assert!(r.is_err());
            all_back(&pool);
        }
    }

    #[test]
    fn more_helpers_than_threads_are_alive_only_without_a_limit() {
        // The calling thread lends its slot and two helpers each run a map of their own (the first one through
        // `map` or `map_within`). The first one's other piece goes to a third helper, and the first, its own piece
        // done, waits for it. Without a limit it lends its slot, the second one's map starts a fourth helper on it,
        // and four are alive in a pool of three threads. In a pool fitted to a limit it keeps its slot, so no more
        // helpers are alive than threads (a heap for each).
        let within = |ms: u128, done: &dyn Fn() -> bool| {
            let t0 = std::time::Instant::now();
            while !done() && t0.elapsed().as_millis() < ms {
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
        };
        for (keep, budgeted) in [(false, false), (true, false), (false, true), (true, true)] {
            // Without a limit the fourth helper must come: wait for it as long as `until` does.
            let wait = if keep { 200 } else { 10_000 };
            let pool = Pool::build(3, keep);
            let (lent, third, fourth) = (AtomicBool::new(false), AtomicBool::new(false), AtomicBool::new(false));
            let most = AtomicUsize::new(0);
            let count = || most.fetch_max(pool.live.load(Ordering::SeqCst), Ordering::SeqCst);
            std::thread::scope(|s| {
                assert!(pool.helper(s, || {
                    assert!(until(|| lent.load(Ordering::SeqCst)));
                    let me = std::thread::current().id();
                    let piece = |_| {
                        if std::thread::current().id() == me {
                            assert!(until(|| third.load(Ordering::SeqCst)));
                        } else {
                            third.store(true, Ordering::SeqCst);
                            count();
                            within(wait, &|| fourth.load(Ordering::SeqCst));
                            count();
                        }
                    };
                    if budgeted {
                        // The first two pieces fit the budget together; the third runs alone after them.
                        map_within(Some(&pool), None, &[1, 1, 5], 2, piece);
                    } else {
                        map(Some(&pool), 2, None, piece);
                    }
                }));
                assert!(pool.helper(s, || {
                    within(wait, &|| third.load(Ordering::SeqCst) && pool.free.load(Ordering::SeqCst) > 0);
                    let me = std::thread::current().id();
                    map(Some(&pool), 2, None, |_| {
                        if std::thread::current().id() == me {
                            within(wait, &|| fourth.load(Ordering::SeqCst));
                        } else {
                            fourth.store(true, Ordering::SeqCst);
                            count();
                        }
                    });
                }));
                pool.release();
                lent.store(true, Ordering::SeqCst);
            });
            pool.take_back();
            assert_eq!(most.load(Ordering::SeqCst), if keep { 3 } else { 4 }, "keep {keep}, budgeted {budgeted}");
            all_back(&pool);
            // The calling thread of a map lends its slot in both modes: its own piece waits for the helper's.
            let pool = Pool::build(2, keep);
            let (me, started) = (std::thread::current().id(), AtomicBool::new(false));
            map(Some(&pool), 2, None, |_| {
                if std::thread::current().id() == me {
                    assert!(until(|| started.load(Ordering::SeqCst)));
                } else {
                    started.store(true, Ordering::SeqCst);
                    assert!(until(|| pool.free.load(Ordering::SeqCst) > 0), "keep {keep}: the caller kept its slot");
                }
            });
            all_back(&pool);
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_fitted_pool_keeps_helpers_slots_only_under_a_limit() {
        let keep = Pool::fitted(3, 0, 0).keep;
        if std::env::var_os("GPRESS_TEST_UNDER_LIMIT").is_some() {
            // The run below: it must see its limit, and never starts another.
            assert!(keep, "no limit seen under ulimit -v");
            return;
        }
        assert_eq!(keep, address_space_limit().is_some());
        if !keep {
            // The same test again under a limit (bash's `ulimit -v`, in KiB: under 4 GiB, which a 32-bit usize holds).
            let me = std::env::current_exe().unwrap();
            let name = "par::tests::a_fitted_pool_keeps_helpers_slots_only_under_a_limit";
            let out = std::process::Command::new("bash")
                .env("GPRESS_TEST_UNDER_LIMIT", "1")
                .args(["-c", "ulimit -v 4000000 && exec \"$0\" \"$1\" --exact", me.to_str().unwrap(), name])
                .output()
                .unwrap();
            assert!(out.status.success() && String::from_utf8_lossy(&out.stdout).contains("1 passed"), "{out:?}");
        }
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
        // Exactly at the edge, with a heap for each of the threads.
        let need = |t: usize| t * (heap + 64 * MIB) + 192 * MIB;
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
