# tab — terminal sessions that survive a reboot

A small tmux-like tool for servers: sessions with windows, a status line, Ctrl+X key bindings.
Unlike tmux, it comes back by itself after a reboot, restarts the commands that were running
at shutdown, and keeps a full log of every window on disk.

Requires `bash` and `less` on the server.

## Install

```bash
cargo install --git https://github.com/lifr0m/tmux-tab
```

```bash
tab install
```

Run `tab install` once: after that systemd starts tab on boot. It records the path of the
binary (`~/.cargo/bin/tab`), so leave the file where it is.

### Update

```bash
cargo install --git https://github.com/lifr0m/tmux-tab --force
```

The running server keeps the old version until it restarts: after a reboot, or after
`systemctl restart tab` (root) / `systemctl --user restart tab`. Such a restart stops running
commands and starts them again, just like a reboot.

### Uninstall

```bash
tab uninstall
```

```bash
cargo uninstall tab
```

```bash
rm -rf ~/.local/share/tab
```

The last command deletes saved sessions and all window logs.

## Commands

| Command | What it does |
|---|---|
| `tab new NAME` | create a session and attach |
| `tab new -d NAME` | create a session in the background |
| `tab attach NAME` (`tab a NAME`) | attach to a session |
| `tab ls` | sessions and windows, and what runs in them |
| `tab kill NAME` | close a session |
| `tab log NAME[:N]` | view a window's log with search (`\| grep` works too) |
| `tab save NAME[:N] FILE` | save a window's full log to a file |
| `tab install` / `tab uninstall` | enable / disable start on boot |

`tab` with no arguments only prints help.

## Inside a session: Ctrl+X, then

| Key | Action |
|---|---|
| `c` | new window |
| `n` / `p` / `l` | next / previous / last window |
| `0`–`9` | window by number |
| `,` | rename window |
| `x` | kill window |
| `[` | view the window's log, search |
| `]` | save the log to a file |
| `w` | list all sessions and windows |
| `(` / `)` | previous / next session |
| `$` | rename session |
| `d` | detach (closing the terminal works too) |
| `Ctrl+X` | send Ctrl+X to the program |

The bottom line shows the session and its windows, like tmux: `[web] 0:api* 1:worker-`
(`*` is the current window, `-` the previous one). After Ctrl+X it shows a key hint.
Keys also work in the Russian keyboard layout (same physical keys).

In the log viewer: `/` search, `n` next match, `F` follow new lines, `q` quit.

## Reboot

All sessions and windows come back in the same directories, with the old output visible.
A command is started again **only if it was running at shutdown**: if it was stopped with
Ctrl+C or had exited by itself, it is not restarted.

Without `tab install`, everything works until the reboot; after it, the first `tab` command
starts the server and restores everything.

## Logs

Each window has a log at `~/.local/share/tab/windows/<id>/log`: plain text without
terminal control codes (colors kept). When it reaches 256 MB it is renamed to `log.1`
and a new `log` starts, so a window uses at most ~512 MB.
