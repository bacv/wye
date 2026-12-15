🫲 wye 🫱

> Wye is reverse tee.

Run a program in a terminal session that keeps running, and that the keyboard, scripts, other
programs and invited peers on other machines can all type into. Like `tmux`, without the windows.
Linux and macOS.

## Usage

```
$ wye                        # start the shell in session 1 and attach to it
$ wye -d vim notes           # start vim in a session in the background
2
$ wye attach 2               # show it here; wye takes no key for itself
$ echo "ls -l" | wye send 1  # type into session 1
$ wye tap 1                  # print what it shows, until Ctrl-C
$ wye list
1  bash  /home/me  1 terminal  0 peers  0 unused codes  up 5m
2  vim notes  /home/me  0 terminals  0 peers  0 unused codes  up 1m
$ wye detach 2               # take it off every terminal; it keeps running
$ wye kill 2
```

Writing to the named pipe of a session types into it too:
`echo "ls -l" > "$XDG_RUNTIME_DIR/wye/1"`.

### Sharing a session

On the machine with the session:

```
$ wye invite 1
50412:J_bg_B2S1g4LlnLF5nw59P7uAhM6HDp9jFGLtPlGnis
```

On the other machine, with the first machine's address in front of that line:

```
$ wye attach 10.0.0.1:50412:J_bg_B2S1g4LlnLF5nw59P7uAhM6HDp9jFGLtPlGnis
```

A code works once and for 10 minutes; `wye invite --watch` prints one that can only watch. The
peer talks to the host over UDP, keeps going when its address changes, comes back on its own when
the connection drops, and over a slow link shows typed characters at once, as mosh does. `wye peers`, `wye kick` and `wye revoke` manage who is in.

### Pipes

Another program can carry a session instead of a connection:

```
$ wye attach --via 'ssh host wye serve 3'
```

`wye --help` lists every command. [SPEC.md](SPEC.md) describes how it behaves, and the crate
offers the same commands as functions.

## Install

```
cargo install --path .
```

## License

MIT
