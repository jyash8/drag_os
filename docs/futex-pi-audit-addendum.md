# FUTEX PI ops — evidence-gated decision addendum (DragOS)

Worker: @futex-pi-lite (swarm sw_1ae0f9e8). Scope: `sys_futex` PI ops only.
Decision: **B — no code change.** Deliverable is this addendum + implementation
plan. The semantics-safe subset (path A in the brief) does not exist within
the owned files (`arch/x86_64/syscalls/misc.rs`, futex parts of
`tasks/wait.rs`) at an acceptable risk level, and the brief forbids QEMU
verification, which any such subset would need. No speculative code landed.

Base audit: `/tmp/opencode/audit-futex-pi.md` (prior swarm; design sketch in
its final section). This addendum corrects one claim in it (§1 there said
ENOSYS makes contended PI locks "fail loudly in glibc" — host evidence below
shows the plain-lock and unlock paths do the opposite) and adds the
per-op glibc ENOSYS behaviour the brief asked for.

## Evidence sources

- Host glibc **2.44** (`/usr/lib/libc.so.6`), which is also the guest libc
  staged by `scripts/build-fs.sh` — same binary, so host behaviour transfers.
- Probe: `/tmp/opencode/futex-pi-probe/probe.c` (+ `results.txt`), a host
  program that installs a seccomp filter returning ENOSYS for one futex op
  at a time (simulating DragOS exactly) and records `pthread_*` return
  codes. Reference (no filter) runs under `strace -e trace=futex`.
- glibc master sources fetched for mechanism explanation
  (`nptl/futex-internal.c` `__futex_lock_pi64`,
  `nptl/pthread_mutex_lock.c`, `pthread_mutex_timedlock.c`,
  `pthread_mutex_trylock.c`, `pthread_mutex_unlock.c`,
  `sysdeps/nptl/futex-internal.h`). Line-level mechanisms below cite the
  probe (2.44 binary) as primary; master is corroboration.
- Linux v6.6 `kernel/futex/{syscalls,pi,core}.c` fetched for kernel
  semantics (`do_futex`, `futex_lock_pi_atomic`, `wake_futex_pi`,
  `futex_unlock_pi`, `exit_pi_state_list`).
- DragOS tree in this worktree; line refs are to it.
- FF demand evidence: none yet. Coordinator FF runs so far show no
  futex-PI ENOSYS hits (early deaths before contended PI locks). The
  once-per-op `[enosys] futex op=` trace already in
  `misc.rs:223-248,516-520` remains the tripwire for future runs.

## Per-op: what glibc 2.44 does when the kernel returns ENOSYS

Reference (working kernel) syscall usage observed under strace:
`pthread_mutex_lock` contended PI -> `FUTEX_LOCK_PI` (NULL timeout);
realtime `pthread_mutex_timedlock` -> `FUTEX_LOCK_PI` + absolute
CLOCK_REALTIME abstime; `pthread_mutex_clocklock(CLOCK_MONOTONIC)` ->
`FUTEX_LOCK_PI2` + monotonic abstime; contended unlock with a waiter ->
`FUTEX_UNLOCK_PI`. All bare (no FUTEX_PRIVATE bit) for a default-private
PI mutex — glibc's `__lll_private_flag(private)` encoding is inverted
relative to intuition (`sysdeps/nptl/lowlevellock-futex.h` comment:
"the definition seems to be backwards. But it is not"), so **DragOS
cannot distinguish private from shared PI futexes by the PRIVATE bit**
for glibc callers. Word layout (host `<linux/futex.h>`): WAITERS
`0x80000000`, OWNER_DIED `0x40000000`, TID_MASK `0x3fffffff` — matches
the robust walk's mask/rewrite at `tasks.rs:1829-1830`.

| Op (DragOS now: ENOSYS) | glibc caller | ENOSYS result (probe) | Class |
|---|---|---|---|
| LOCK_PI (6) | `pthread_mutex_lock`, contended | returns **0 instantly**, overlap detected (`OVERLAP=1`, worker entered while main held) | fake success |
| LOCK_PI (6) | `pthread_mutex_timedlock` (realtime abstime) | returns **EINVAL (22) instantly** | loud fail |
| LOCK_PI (6) | lock after owner death (robust) | returns **EOWNERDEAD** | fake takeover |
| LOCK_PI2 (13) | `pthread_mutex_clocklock(CLOCK_MONOTONIC)` | returns **EINVAL (22) instantly** | loud fail |
| UNLOCK_PI (7) | `pthread_mutex_unlock` with parked waiter | unlock returns **0**, waiter **hangs forever** | fake success + lost wake |
| TRYLOCK_PI (8) | `pthread_mutex_trylock`, contended by live owner | **EBUSY**, syscall never issued (userspace CAS path) | unreachable |
| TRYLOCK_PI (8) | trylock after owner death | returns **EOWNERDEAD** (glibc clears OWNER_DIED itself) | fake takeover |
| WAIT_REQUEUE_PI (11), CMP_REQUEUE_PI (12) | PI condvars | never issued by glibc 2.44 (reference trace: WAIT_BITSET/WAKE + LOCK_PI relock); blocking both ops changes nothing | unreachable via glibc |

Mechanisms (why):

- `__futex_lock_pi64` converts `-ENOSYS` to `-EINVAL` (the
  `FUTEX_LOCK_PI2 is not available on this kernel` branch), and its
  switch then *returns* EINVAL instead of `futex_fatal_error()`. Probe
  confirmation: returning a marker errno (1006) instead of ENOSYS aborts
  with "The futex facility returned an unexpected error code." — ENOSYS
  is the one error glibc deliberately translates.
- Plain `pthread_mutex_lock` PI path ignores the `__futex_lock_pi64`
  result except for ESRCH/EDEADLK (which park forever on a dummy futex),
  then falls through, reads the word, and returns 0 — i.e. it assumes
  any non-ESRCH/EDEADLK result means "kernel handed me the lock".
  ENOSYS->EINVAL therefore becomes fake success. This is the same
  corruption the pre-audit `_ => 0` stub caused, now one layer up.
- `pthread_mutex_timedlock`/clocklock returns `e` when `e != 0`
  (non-timeout, non-ESRCH/EDEADLK), so EINVAL fails loudly.
- `pthread_mutex_unlock` PI path calls `futex_unlock_pi(...)` and
  discards its return (the wrapper explicitly returns ENOSYS — its
  comment says ENOSYS is "used to check if PI futexes are supported").
  With no kernel handoff the parked waiter is never woken.
- `pthread_mutex_trylock` only issues TRYLOCK_PI when the word has
  OWNER_DIED set; it maps only EWOULDBLOCK to EBUSY and otherwise falls
  through to the OWNER_DIED takeover branch (clear bit, mark
  inconsistent, return EOWNERDEAD) trusting the kernel to have stored
  its tid. Under ENOSYS the word is 0 after glibc clears the bit, so a
  second trylocker's userspace CAS 0->tid also "succeeds".
- If no waiter is parked, unlock/lock/trylock are pure userspace CAS
  and never reach the kernel — which is why uncontended PI mutexes work
  today and why FF can run until first contention.

Net: today's ENOSYS is loud only for timed/clock locks. For the plain
lock/unlock pair it is silent corruption (double ownership, then a
hang on the real owner's unlock). That makes a correct implementation
more urgent than the base audit implied, but it does not make a risky
half-implementation safer: a buggy handoff hangs or double-owns too,
and now with kernel-assigned ownership words that are harder to debug.

## Verified Linux semantics (needed by any implementation)

From v6.6 `do_futex`/`futex_init_timeout`/`pi.c`:

- `FUTEX_LOCK_PI`: timeout (if any) is **absolute CLOCK_REALTIME**,
  forced (`flags |= FLAGS_CLOCKRT`; `futex_init_timeout` does not
  monotonic-convert LOCK_PI). The CLOCK_REALTIME *bit* on LOCK_PI is
  `-ENOSYS` in `do_futex` (allowed only for WAIT_BITSET,
  WAIT_REQUEUE_PI, LOCK_PI2) — DragOS's gate at `misc.rs:279-286`
  already matches. Invalid timespec -> EINVAL; bad pointer -> EFAULT.
- `FUTEX_LOCK_PI2`: absolute timeout, clock selected by the
  CLOCK_REALTIME bit (else monotonic).
- There is **no WAIT_BITSET combination for PI ops**: bitset is a
  separate cmd (9/10), not a flag. `val3` is unused by LOCK_PI/PI2/
  TRYLOCK_PI/UNLOCK_PI in `do_futex`. So the brief's "WAIT_BITSET combos
  returning EINVAL for PI" does not exist in Linux; the only EINVALs are
  invalid timespec, unaligned uaddr, and mixed waiter types (below).
- `futex_lock_pi_atomic` (under per-futex hash-bucket lock):
  `(word & TID_MASK) == my tid -> -EDEADLK` (direct self-deadlock;
  transitive cycles are caught later in rtmutex proxy enqueue).
  Word tid==0 (incl. OWNER_DIED-only): takeover
  `newval = (uval & OWNER_DIED) | mytid` (+WAITERS if requested).
  Else first waiter sets WAITERS, then attaches to owner's pi_state;
  owner exiting -> `-EAGAIN` (retry after exit completes) or `-ESRCH`
  (owner gone); owner in PF_EXITING limbo -> `-EBUSY` (wait for DEAD).
- `wake_futex_pi` (unlock handoff): `newval = FUTEX_WAITERS |
  new_owner_tid` — **clears OWNER_DIED, always sets WAITERS** while
  pi_state lives. (The brief sketch's "preserve OWNER_DIED on transfer"
  is wrong vs Linux and vs glibc: glibc treats a post-lock OWNER_DIED
  bit as a died-takeover and returns EOWNERDEAD to the *new* owner.)
- `futex_unlock_pi`: `(word & TID_MASK) != mytid -> -EPERM`; top waiter
  exists but pi_state NULL (plain WAIT waiter mixed in) or owner !=
  current -> `-EINVAL`; no waiters -> cmpxchg word to **0** (both bits
  cleared).
- TRYLOCK_PI = `futex_lock_pi(..., trylock=1)`: contended-by-live-owner
  -> `-EWOULDBLOCK` (glibc maps to EBUSY); died-owner takeover as above.
- Owner death: `exit_pi_state_list` (core.c) hands each owned pi_state
  to its top waiter via rtmutex unlock (new owner woken LOCKED), and
  `futex_exit_release` runs the robust walk. Non-robust PI owners are
  handled by the pi_state path, not the robust list.

## Why path A (owner-tracked plain locking in misc.rs + wait.rs only) is rejected

Each blocker is independently sufficient under the brief's MUST list;
fixing any of them needs files outside the owned globs and/or QEMU
race testing the brief forbids.

1. **Owner death with parked waiters cannot be handled in owned files.**
   `tasks.rs:exit_robust_list_walk` (not owned) sets OWNER_DIED for PI
   entries and deliberately does not wake them (`tasks.rs:1830,1837`,
   `!pi` gate, comment "Linux wakes PI futexes in exit_pi_state").
   For non-robust PI mutexes the walk never visits the word at all.
   A subset waiter parked on `FUTEX_WAIT_QUEUE` would hang forever
   (infinite LOCK_PI) or until its deadline (timedlock) — the exact
   lost-wakeup the subset exists to prevent. The Linux fix is an
   `exit_pi_state_list` equivalent in `tasks.rs` exit path plus exec
   teardown — outside scope. Workarounds (periodic 1ms re-park polling
   of PI waiters) corrupt deadline semantics, burn wakeups under
   contention, and are speculative.
2. **No hb-lock equivalent; handoff vs timeout claim is not atomic.**
   Linux serializes (word cmpxchg, pi_state attach, waiter dequeue)
   under the hash-bucket lock + pi_state wait_lock. DragOS's candidate
   serialization (SCHEDULER -> FUTEX_WAIT_QUEUE held across a uaccess
   cmpxchg) faults into demand paging (mm_lock/FRAME_ALLOCATOR) with
   IF masked by the spinlock — against AGENTS §1's mm-lock corollary
   and the WAKE_OP precedent (cmpxchg loop with no locks held,
   `misc.rs` FUTEX_WAKE_OP). Without it, the timer-wheel claim
   (`time.rs:expire_timers` clears `pending_block` under try_lock,
   lock-free) races ownership transfer: word ends up storing a
   timed-out waiter's tid, stranding the lock. A correct design needs
   fault-in-before-lock + per-key lock ordering work and race probes.
3. **Waiter-kind discrimination touches smp.rs and syscalls/mod.rs.**
   PI waiters would share `PendingBlock::Futex { uaddr, expected,
   deadline, pid, private, bitset }` (`tasks/wait.rs:50`) with plain
   WAIT and the seccomp USER_NOTIF park (`syscalls/mod.rs:729`,
   outside owned globs — adding a kind field breaks it). The smp park
   recheck (`smp.rs:988`) compares `*uaddr != expected`; PI word churn
   (WAITERS set, handoff rewrite) makes `expected` semantics
   load-bearing there, in a file we may not touch and may not QEMU-test.
   Mixed plain/PI waiters and plain CMP_REQUEUE retargeting a PI waiter
   (`tasks/wait.rs:852` requeue, no kind check) must return/avoid
   EINVAL per Linux; with only the bitset field as a covert kind tag
   (0 = PI) this is fragile and unprovable without a guest probe.
4. **Exit-race and transitive-deadlock semantics need per-thread PI
   state.** Distinguishing `-EAGAIN` (owner mid-exit, retry) from
   `-ESRCH` (owner gone) and `-EBUSY` (wait for DEAD) needs
   `pi_lock`/`futex_state` per Thread (tasks.rs, not owned).
   Transitive EDEADLK needs a blocked-on chain; `PendingBlock` records
   only uaddr, and finding threads by tid mid-walk races word changes.
   Direct self-relock EDEADLK is easy but is also pre-checked by
   glibc for ERRORCHECK mutexes, and for NORMAL mutexes glibc parks
   forever on EDEADLK — a behavioural cliff that needs guest proof.
5. **Shared-futex keying.** Linux keys by (mapping, offset). DragOS
   matches by VA (+pid when private, `tasks/wait.rs:696`). For
   PTHREAD_PROCESS_SHARED PI mutexes in MAP_SHARED memory at different
   VAs per process, wakes miss and waiters hang. Restricting to
   "private" via the PRIVATE bit is impossible for glibc (bare ops,
   above). A pi_state registry must key on physical identity — new
   infrastructure, not a small diff.
6. **No verification possible.** The brief forbids QEMU; the only gate
   left is build-kernel. Every race above (handoff/timeout, park-window,
   exit-race) is exactly the class that compiles fine and corrupts
   silently. The prior audit's own §2b note (a known requeue race left
   unfixed for lack of QEMU) sets the precedent: document, don't half-build.

Explicitly *not* blockers (sanctioned by the brief): no priority
boost and FIFO wake order (mutual exclusion is preserved; it is
priority-inversion latency, not correctness), and EINTR deferral
(existing Futex park is not signal-interruptible; Linux timedlock
returns EINTR, plain lock glibc ignores it — a documented deviation
to close in the full design, not a mutex-integrity break).

Also rejected: TRYLOCK_PI alone as a "safe subset". Its only glibc
reachability is the OWNER_DIED case, where ENOSYS already yields
EOWNERDEAD; a kernel takeover there is only correct if belt-and-braces
against concurrent trylockers/unlockers (blockers 2-3), and it would
not fix LOCK_PI fake-success. Half a protocol is not safer than none.

## Implementation plan (full replacement, staged)

Keep ENOSYS + once-per-op trace until stage 3 passes guest probes.

1. **pi_state registry + per-thread state** (tasks.rs, sched
   plumbing — coordinator to assign): `PiState { key, owner, waiters
   (prio-ordered), refcount }` keyed by futex identity
   (mapping/phys page + offset, resolving the shared-keying blocker);
   per-Thread `pi_state_list`, `pi_lock`, `futex_state`
   (OK/EXITING/DEAD), `blocked_on` for chain walks. Define lock order
   vs SCHEDULER/FUTEX_WAIT_QUEUE/mm_lock and the fault-in protocol:
   fault the user word in *before* taking the per-key lock, then
   cmpxchg under it (never fault under SCHEDULER).
2. **Waiter kind** (tasks/wait.rs + smp.rs park arm + mod.rs seccomp
   construction): tag Futex waiters PI vs plain (new field or
   variant); park recheck for PI waiters keys on ownership transfer,
   not `*uaddr != expected` equality with a stale expected word.
   Plain wake/requeue must skip (or EINVAL on) PI waiters per Linux.
3. **LOCK_PI / TRYLOCK_PI / LOCK_PI2** (misc.rs): Linux word protocol
   exactly (takeover preserves OWNER_DIED; first waiter sets WAITERS;
   direct EDEADLK; exit-race EAGAIN/ESRCH/EBUSY handling; LOCK_PI
   forced-realtime absolute timeout, LOCK_PI2 clockbit, invalid ts
   EINVAL, bad ptr EFAULT; CLOCKRT bit on LOCK_PI stays ENOSYS).
   FIFO order acceptable initially; priority order when stage 5 lands.
   Guest probes (via /dev/ttyS0, AGENTS §0a): contended handoff,
   self-relock EDEADLK (errorcheck + timed), timedlock realtime and
   monotonic timeouts, died-owner takeover returns EOWNERDEAD.
4. **UNLOCK_PI**: EPERM non-owner; handoff `WAITERS|new_tid` (clears
   OWNER_DIED) to top waiter, wake it LOCKED; no waiters -> word 0.
   Probe: non-owner unlock EPERM; handoff chain order; unlock by
   woken owner again.
5. **Exit paths** (tasks.rs): `exit_pi_state_list` equivalent before
   the robust walk — hand each owned PI lock to top waiter (word
   `OWNER_DIED|WAITERS|new_tid` per Linux exit semantics, wake LOCKED);
   robust walk then handles only non-PI OWNER_DIED + pending_op.
   Exec teardown analogue (`futex_exit_release` on morph). Probes:
   owner dies with waiter parked (lock + timedlock), owner dies
   non-robust (waiter must not hang silently — Linux ESRCH/park
   semantics for subsequent lockers), waiter dies while queued.
6. **WAIT_REQUEUE_PI / CMP_REQUEUE_PI**: only on demand evidence
   (glibc 2.44 does not use them; musl/raw callers might). Port the
   requeue.c proxy-trylock state machine; do not improvise. Until
   then they stay ENOSYS (unreachable via guest glibc condvars).
7. **Boost (optional, last)**: real `sched_setscheduler` storage +
   effective priority feeding CFS placement or an RT band; wake order
   by effective priority. Not required for correctness.

Enablement gate: stages 3-5 guest probes pass **and** either the
ENOSYS trace fires in a coordinator FF run or a probe reproduces
contended-PI corruption on stock DragOS. Until then ENOSYS+trace is
the shipped behaviour (loud for timedlock today; plain-lock
fake-success is a known glibc-side hazard documented above, not
something a half-implementation improves).

## Verification of this decision

- No code changed (`misc.rs`, `wait.rs`, `tasks.rs` untouched in this
  commit); doc-only, so no build-kernel run was needed or performed.
- Host probe results: `/tmp/opencode/futex-pi-probe/results.txt`
  (glibc 2.44, seccomp-simulated ENOSYS per op; reference traces via
  strace). NO QEMU run, per brief.
