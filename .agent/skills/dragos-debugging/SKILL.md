---
name: dragos-debugging
description: Use when debugging DragOS kernel or guest failures - intermittent crashes, hangs, loader or undefined-symbol errors, GTK/Mesa aborts, missing files in the image, TLB shootdown timeouts, or when a QEMU run produces no output at all.
---

# DragOS Debugging

Fast debugging here is about the evidence loop, not raw effort: every boot is
expensive, so each one must answer exactly one question, and every "no output"
must be explained before the next theory is allowed.

## The loop

1. **State the question before launching a run.** "Does X reach Y?" - write it
   down. When the run returns, answer THAT question from the markers, then
   pick the next one. Never launch a run from a theory you have not checked.
2. **Peel one layer per run.** Each result usually removes one layer (root
   guard -> profile -> loader -> GTK -> GL). Getting two layers at once is a
   bonus; assuming two is how runs get wasted.

## Never trust a silent result

"No output" almost never means "nothing happened". Before believing it, rule
out these four, in this order:

- **Hidden sink**: after the compositor takes the VT, shell writes go to an
  invisible VT while only kernel `print!` reaches COM1. Write the marker to
  `/dev/ttyS0` explicitly.
- **Missing guest utility**: the guest has no `grep`, `head`, `tail`, `cut`,
  `dd`. A pipeline that "did nothing" may have died at the first missing
  command, with its stderr eaten by `2>/dev/null`. Use bash builtins
  (`while IFS= read -r l; do ...; done`, `case`, arrays) and never hide
  stderr while bringing a tool up.
- **Buffering**: logs redirected to a file are block-buffered. A run that
  "printed nothing" may have printed a lot that was flushed only at exit.
- **Stopped shell**: a session that takes the terminal foreground process
  group can stop the shell (`SIGTTOU`/`SIGTTIN`) - the marker then never
  runs. `setsid` the session (but verify the session still runs!) or
  `set +m`, and write markers to the serial device.

## Bound everything

- Every run gets `timeout`. Every background job gets killed by pid.
- **Never `while read < file` on a file a surviving process still writes** -
  it never reaches EOF. Use `read -t 1`, or read a bounded copy (`dd count`),
  or stream LD_DEBUG to the console and read the last lines from the capture.
- Kill the whole tree when children keep fds open; children outlive the
  launcher.

## Staging truth before theory

The staging tree is not the image, and a build can succeed while changing
nothing:

- Check the actual image: `debugfs -R "ls /path" disk.img` (run `e2fsck -fy`
  conceptually - debugfs may refuse right after a write).
- A build script with an internal stamp can short-circuit and stage nothing;
  if a new file is absent after `BUILD=0`, that is the first thing to check,
  not the last.
- md5 the same file in the guest and on the host before blaming the loader.

## Name your faults

Make failures say which object they were in:

- VMA path dump on user faults (`[NULL-DEREF] ... path=...`).
- `[ffsys]` trace with a per-slot budget so one process cannot starve another.
- `LD_DEBUG=libs,symbols` (print the LAST lines - the wedge is at the end).
- `/proc/thread_states` for hangs; `[TIMING] ... found=[...]` for the harness.

## One build, one QEMU

- Never edit sources a build is consuming: an md5 guard before/after a build
  proves whether the binary matches the tree.
- Interpret `BUILD=1` BEFORE reading any test result - tests after a failed
  build ran on the previous image.
- One QEMU at a time; two `build-fs` runs racing on `disk.img` is corruption.

## Intermittent = counter, not rerun

An intermittent bug is not reproduced by rerunning the same test; it is
caught by making the event countable: add a counter at the hypothesis point
(`pcid_clean_no_flush`, late acks), stress many cycles in one boot (soak
probes, dlopen churn, fork/exec churn), or A/B a flag. Then the evidence
decides between hypotheses instead of the next crash.

## Verify the premise

Briefs, STATUS lines and worker reports go stale. Before building on a claim,
grep the tree for it. "Already fixed" is a claim; `file:line` is evidence.
