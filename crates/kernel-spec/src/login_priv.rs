//! Formal verification of login(1)'s privilege-drop sequence.
//!
//! Source: `userspace/login/login.c`, `start_session` (~:230-280):
//! `if (initgroups(name, a->gid) != 0 && setgroups(0, NULL) != 0) exit(1);`
//! then `if (setgid(a->gid) != 0 || setuid(a->uid) != 0) exit(1);`
//!
//! Security property: /etc/shadow is root:root 0640, readable iff euid == 0
//! or the process is in group 0. login starts as root with root's groups
//! ([0]); setgid/setuid alone do not drop supplementary groups, so without
//! the initgroups/setgroups step the user keeps group 0.
//!
//! Scope: the ordering/decision structure, not the kernel's setgroups/
//! initgroups implementations or the passwd/group lookup. A setgid/setuid
//! failure exits with euid still 0 (the `||` short-circuit skips setuid after
//! a failed setgid); that partial state is collapsed to euid 0, which is all
//! the shadow-read predicate observes.

use vstd::prelude::*;

verus! {

/// Account facts login obtained from /etc/passwd (+ /etc/group).
pub struct Account {
    pub uid: int,
    pub gid: int,
    /// Supplementary groups: initgroups' result from /etc/group.
    pub groups: Seq<int>,
}

/// login runs as root.
pub spec const LOGIN_EUID: int = 0;

/// /etc/shadow root:root 0640: readable with euid 0 or membership in group
/// 0. The primary gid is irrelevant -- the file's group is 0.
pub open spec fn can_read_shadow(groups: Seq<int>, euid: int) -> bool {
    euid == 0 || groups.contains(0)
}

/// Group step in source order: initgroups first, only on failure the
/// fail-closed fallback setgroups(0, NULL). None = exit(1) before setuid.
pub open spec fn drop_groups(
    account_groups: Seq<int>,
    initgroups_ok: bool,
    setgroups_ok: bool,
) -> Option<Seq<int>> {
    if initgroups_ok {
        Some(account_groups)
    } else if setgroups_ok {
        Some(Seq::empty())
    } else {
        None
    }
}

/// End state of start_session's drop sequence.
pub struct EndState {
    /// setuid was reached and succeeded.
    pub dropped: bool,
    pub euid: int,
    pub groups: Seq<int>,
}

/// The sequence in C order: groups, gid, uid. A failed group step exits
/// before setgid/setuid; a failed setgid exits before setuid.
pub open spec fn run_session(
    inherited: Seq<int>,
    acct: Account,
    initgroups_ok: bool,
    setgroups_ok: bool,
    setgid_ok: bool,
    setuid_ok: bool,
) -> EndState {
    match drop_groups(acct.groups, initgroups_ok, setgroups_ok) {
        Some(groups) => {
            if setgid_ok && setuid_ok {
                EndState { dropped: true, euid: acct.uid, groups }
            } else {
                EndState { dropped: false, euid: LOGIN_EUID, groups }
            }
        }
        None => EndState { dropped: false, euid: LOGIN_EUID, groups: inherited },
    }
}

/// The property a completed drop must establish.
pub open spec fn shadow_safe(end: EndState) -> bool {
    !end.dropped || !can_read_shadow(end.groups, end.euid)
}

/// The buggy variant: setuid/setgid only, no group drop -- the inherited
/// supplementary groups stay exactly as root left them.
pub open spec fn run_session_no_group_drop(inherited: Seq<int>, acct: Account) -> EndState {
    EndState { dropped: true, euid: acct.uid, groups: inherited }
}

/// The fail-closed outcome: still root, groups untouched.
pub open spec fn stayed_root(end: EndState, inherited: Seq<int>) -> bool {
    !end.dropped && end.euid == LOGIN_EUID && end.groups == inherited
}

// ── proofs ────────────────────────────────────────────────────────────────

/// (1) A successful drop to a non-root account that is not itself in group
/// 0 leaves the session unable to read /etc/shadow -- the inherited group 0
/// is gone (replaced by the account's groups, or by the empty fallback). An
/// account deliberately configured into group root keeps shadow access;
/// what the drop removes is the *inherited* group.
pub proof fn dropped_nonroot_cannot_read_shadow(
    inherited: Seq<int>,
    acct: Account,
    initgroups_ok: bool,
    setgroups_ok: bool,
    setgid_ok: bool,
    setuid_ok: bool,
)
    requires
        acct.uid != 0,
        !acct.groups.contains(0),
    ensures
        shadow_safe(run_session(inherited, acct, initgroups_ok, setgroups_ok, setgid_ok, setuid_ok)),
{
    if initgroups_ok {
        let end = run_session(inherited, acct, true, setgroups_ok, setgid_ok, setuid_ok);
        if end.dropped {
            assert(end.euid == acct.uid);
            assert(end.groups == acct.groups);
            assert(!end.groups.contains(0));
            assert(!can_read_shadow(end.groups, end.euid));
        }
        assert(shadow_safe(end));
    } else if setgroups_ok {
        let end = run_session(inherited, acct, false, true, setgid_ok, setuid_ok);
        if end.dropped {
            assert(end.euid == acct.uid);
            assert(end.groups == Seq::<int>::empty());
            assert(!Seq::<int>::empty().contains(0));
            assert(!end.groups.contains(0));
            assert(!can_read_shadow(end.groups, end.euid));
        }
        assert(shadow_safe(end));
    } else {
        // Both group calls failed: the sequence exits before setuid.
        let end = run_session(inherited, acct, false, false, setgid_ok, setuid_ok);
        assert(!end.dropped);
        assert(shadow_safe(end));
    }
}

/// (2) Counterexample -- the bug the group step prevents: with setgid/setuid
/// but WITHOUT the group drop, a non-root session keeps root's supplementary
/// groups and can still read /etc/shadow.
pub proof fn no_group_drop_can_read_shadow(inherited: Seq<int>, acct: Account)
    requires
        acct.uid != 0,
        inherited.contains(0),
    ensures
        can_read_shadow(
            run_session_no_group_drop(inherited, acct).groups,
            run_session_no_group_drop(inherited, acct).euid,
        ),
{
    assert(run_session_no_group_drop(inherited, acct).euid == acct.uid);
    assert(run_session_no_group_drop(inherited, acct).groups == inherited);
    assert(run_session_no_group_drop(inherited, acct).groups.contains(0));
    assert(run_session_no_group_drop(inherited, acct).euid != 0);
}

/// (3) Fail closed: when initgroups fails and the setgroups(empty) fallback
/// also fails, the sequence exits before setgid/setuid. The process is still
/// root with its untouched inherited groups -- the only alternative outcome
/// is "did not drop", never "setuid with stale groups".
pub proof fn group_drop_failure_does_not_proceed(
    inherited: Seq<int>,
    acct: Account,
    initgroups_ok: bool,
    setgroups_ok: bool,
    setgid_ok: bool,
    setuid_ok: bool,
)
    requires
        !initgroups_ok,
        !setgroups_ok,
    ensures
        stayed_root(run_session(inherited, acct, initgroups_ok, setgroups_ok, setgid_ok, setuid_ok), inherited),
{
    let end = run_session(inherited, acct, false, false, setgid_ok, setuid_ok);
    assert(!end.dropped);
    assert(end.euid == LOGIN_EUID);
    assert(end.groups == inherited);
}

fn main() {
    // Entry point for Verus verification.
}

} // verus!
