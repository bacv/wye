# wye spec

wye is reverse tee: it joins several inputs into one terminal session. A session runs a program in
a terminal that the keyboard, scripts and other programs can all type into, and that keeps running
when no terminal shows it. Linux and macOS.

## 1. Server

1.1 One wye server runs per user. It holds all sessions of that user.

1.2 There is nothing to install or enable. Any wye command starts the server in the background if
it is not running.

1.3 Commands talk to the server over a unix socket in a directory only the same user can open.
Commands are never reachable from the network. A session is reachable from the network only for
peers the user invited to it (8).

1.4 The directory is `$WYE_DIR`, or `$XDG_RUNTIME_DIR/wye`, or `/tmp/wye-UID`.

1.5 The server listens for peers on one UDP port for all sessions, by default a random port in the
50k range. It listens only while there is at least one code that works or one peer.

1.6 User can set the port with `-p` flag and the address with `-b` flag of `wye invite`. If the
server already listens on a different port, the command fails.

1.7 The server exits when no sessions are left.

1.8 The server does not survive a reboot. Sessions are not restored.

## 2. Commands

2.1 Every command has a short form:

```
wye new      n    start a session
wye attach   a    show a session in this terminal
wye detach   d    take a session off its terminals
wye send     s    type into a session
wye tap      t    print what a session shows
wye list     ls   print all sessions
wye invite   i    print a code for a session
wye peers    p    print the peers of a session
wye kick     k    disconnect a peer
wye revoke   r    cancel unused codes
wye serve         speak for a session on a pipe
wye kill          end a session
```

2.2 `wye kill` and `wye serve` have no short form on purpose.

2.3 `wye` without a command does the same as `wye new`.

2.4 Commands that act on one session (attach, detach, send, tap, invite, peers, kick, revoke,
serve, kill) take its number as an argument. Without it they use the session they are called in. Outside a session they use the only
session, and fail if there are several.

## 3. Sessions

3.1 `wye new` starts the user's shell in a new session and attaches to it (4). `wye new PROGRAM
ARGS` starts that program instead.

3.2 A session has a number. It gets the lowest free one, or the one given with `-s` flag. If that
number is taken, the command fails.

3.3 With `-d` flag `wye new` does not attach. It prints the number and returns.

3.4 The program starts in the directory and with the environment of the `wye new` command, plus
`WYE` set to the session number.

3.5 A session ends when its program exits, or with `wye kill`. Attached terminals and peers are
told and get their prompt back. The codes of the session stop working.

3.6 `wye kill --all` ends all sessions. The server then exits.

3.7 Inside a session `wye new` and `wye attach` start nothing. They print the number of the
current session and fail.

## 4. Attaching

4.1 `wye attach` shows the session in the current terminal. Keys go to the program, its output
comes back. wye takes no key for itself.

4.2 Several terminals can be attached to one session. All of them see the same output and all of
them can type.

4.3 The session has the size of the terminal that attached last. It follows that terminal when it
is resized.

4.4 The server keeps the last 64 KiB of output of every session. A terminal that attaches gets them
first, so it does not start with an empty screen.

4.5 `wye detach` takes the session off all its terminals, also the terminals of peers and pipes.
Closing a terminal takes the session off that terminal only. The session keeps running in both
cases.

4.6 When the session answers slowly, `wye attach` shows printable characters as they are typed,
before the session shows them, and takes them back if the session shows something else. It never
does so for input that the session has not shown back since the last key that is not a printable
character, so a password typed after Enter stays hidden.

## 5. Input

5.1 `wye send` types its standard input into the session, as if it came from the keyboard, until
the input ends: `echo "ls -l" | wye send 3`.

5.2 Every session also has a named pipe in the server directory, with the session number as its
name. Writing to it does the same as `wye send`: `echo "ls -l" > "$XDG_RUNTIME_DIR/wye/3"`.

5.3 Input from all terminals, peers, `wye send` commands and the pipe is passed on in the order it
arrives. wye adds nothing to it and takes nothing out.

5.4 Sending to a session that does not exist fails. It never waits.

## 6. Output

6.1 `wye tap` prints what the session shows, starting with the kept output (4.4), until the user
presses Ctrl-C or the session ends. Ctrl-C stops the printing only.

6.2 A tap cannot type and does not change the size of the session.

6.3 With `-n` flag `wye tap` prints the kept output only and returns.

## 7. Managing

7.1 `wye list` prints all sessions, one line each: number, program, directory, attached terminals,
peers, unused codes, time up.

7.2 A session that ended is not listed and its output is not kept.

## 8. Sharing

8.1 `wye invite` prints one `port:code` line for a session and returns.

8.2 The code is 32 random bytes, base64 encoded. A peer needs it to join.

8.3 A peer that joined with the code sees the session and types into it, like an attached terminal
(4). The program runs as the user who invited, so the code gives the peer everything that user can
do.

8.4 `wye invite --watch` prints a code that can only watch. Its peer sees the session, cannot type
and does not change the size of the session.

8.5 On the other machine user calls `wye attach host:port:code`. The session shows in that terminal
as in 4. The command returns when the session ends, the session is detached (4.5), the peer is
kicked, or wye gives up (8.7).

8.6 A watching peer leaves with Ctrl-C. A typing peer leaves by closing the terminal, as wye takes
no key for itself (4.1).

8.7 If the connection is lost, `wye attach` reconnects on its own (9.6) and shows the kept output
(4.4) again. It gives up after 10 minutes without a connection. A host that does not answer is tried
until then: one that no longer accepts this peer cannot be told apart from one that is away (9.2).

8.8 `wye peers` prints the peers of a session: number, address, mode, connected or away, time
since.

8.9 `wye kick NUMBER` disconnects that peer for good. It also works on a peer that is away. The
session number, if given, comes after the peer number.

8.10 `wye revoke` makes all unused codes of the session stop working.

8.11 A peer whose `wye attach` returned, or that is away for 10 minutes, is forgotten.

## 9. Connection

9.1 Two wye servers talk using `Noise_NNpsk0_25519_ChaChaPoly_BLAKE2s`. The code is the shared
secret key.

9.2 The code also selects the session. The host answers only if the first message matches a code
that still works. Otherwise it sends nothing.

9.3 One code works for one connection. After that it stops working.

9.4 A code that is not used within 10 minutes stops working. User can change this with `--expire
MINUTES` flag. 0 means the code never expires.

9.5 Codes are created only by commands of the local user, never on request from the network.

9.6 Inside every connection the host gives the peer a fresh code for coming back. Only that peer
knows it. It works once, gives the same access as the code the peer first joined with, and is
replaced on every connection.

9.7 The code for coming back does not expire by 9.4 and is not touched by `wye revoke`. It stops
working when the peer is kicked or forgotten, or the session ends.

9.8 UDP over IPv4. One port carries all sessions and all peers.

9.9 Every packet is encrypted with the keys of its connection (9.1), except the first, which is made
with the code (9.2). The first packet is padded to the largest packet size, so that the answer is
never larger than what asked for it.

9.10 A peer sends the first packet again until the answer comes, for at most 10 seconds. The host
answers a first packet it already accepted with the same answer, and does not use up another code
for it (9.3).

9.11 wye hands over the data in order and without gaps. It sends lost packets again on its own. A
packet counts as lost once 3 packets sent after it are acknowledged, or once one of them is and a
round trip and an eighth has passed since it was sent. A packet that was counted as lost but then
arrives was only overtaken; from then on that many later packets must be acknowledged, up to 64.
When nothing is acknowledged for a little more than a round trip, what is unacknowledged is sent
again. On a path that loses more than a tenth of its packets, a small packet sent alone, and a
repair while few packets are under way, are sent twice. A packet that comes twice, or is replayed by
someone else, is dropped.

9.12 Packets are at most 1200 bytes. The sending rate follows the delay on the path; random loss
alone does not slow it down.

9.13 A peer may change its address while connected. The connection goes on with the address the
last valid packet came from.

9.14 A connection that hears nothing from the other end for 30 seconds is lost (8.7). An idle end
sends a small packet about every 2 seconds so that this does not happen while the other end is
there.

9.15 A peer that leaves (8.6) tells the host so before it closes the connection, and the host
forgets it at once (8.11). A peer that goes silent is away until it comes back or is forgotten.

## 10. Pipes

10.1 Another program can carry a session between two machines in place of the connection of 9. wye
then talks over a pipe: no port, no code, no encryption. Whoever holds the pipe has the access the
command was given.

10.2 `wye serve` speaks for a session on its standard input and output, until the input ends or the
session ends. With `--watch` flag the other end can only watch (8.4).

10.3 `wye attach --via COMMAND` runs COMMAND with `sh -c` and shows the session that the command
speaks for on its standard input and output: `wye attach --via 'ssh host wye serve 3'`.

10.4 What goes through the pipe is what goes through a connection after the code was accepted. The
two ends cannot tell the difference.

10.5 If the command ends before the session does, the connection is lost. `wye attach` runs the
command again and gives up as in 8.7.

10.6 A pipe counts as an attached terminal (7.1), not as a peer. It is not listed by `wye peers`
and cannot be kicked.

## 11. Library

11.1 wye is also a Rust crate. It gives other programs the same commands as functions: list the
sessions, find the current one, start, attach, detach, send, tap, invite and kill.

11.2 Attach gives the program the two ends of a pipe (10) and the messages that go through it, so
the program can show the session itself or carry it somewhere else.

11.3 Start takes the directory and the environment of the program as arguments (3.4).

11.4 The crate talks to the same server over the same socket and starts it the same way (1.2).
