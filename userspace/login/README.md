# login

Getty-style console login for DragOS.

`login` prompts for a user name and a password on the controlling terminal,
authenticates them against `/etc/passwd` and `/etc/shadow` with `crypt(3)`,
then drops to the account's uid/gid and execs the session program:
`/usr/bin/start-session` by default, or the path given as `argv[1]`.

Dependencies: libc and libcrypt only (no PAM, no NSS).

## Build

```
gcc -O2 -o login login.c -lcrypt
```

No `-static`: this host has no static libcrypt (only the shared
`libcrypt.so`), so login links against the shared glibc and libcrypt the guest
already carries. See `INTEGRATION.md` for staging.

## Behaviour

- Password input has terminal echo disabled; the terminal state is restored
  on every exit path (including fatal signals, best effort).
- Unknown or empty users, and wrong passwords, print `Login incorrect` and
  re-prompt; after 5 attempts `login` exits 1.
- `/etc/shadow` hashes (`*` / `!` locked entries always fail) are used when
  the file is readable; otherwise the `/etc/passwd` password field is used,
  where `x` always fails.
- On success the environment is set (`HOME`, `USER`, `LOGNAME`, `SHELL`,
  `PATH`, `TERM` kept if present, `XDG_RUNTIME_DIR=/run/user/<uid>`) and the
  session program is executed with `execv`.

## Files

- `login.c` -- the whole program.
- `README.md` -- this file.
