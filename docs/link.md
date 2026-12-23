# `kova link` — two Macs, one cable or Wi-Fi

A Mac can reach the Kova of another one: its socket (`docs/ipc.md`), and its shell. No SSH, no
account, no address to type. The code is in `src/link/`.

## Use

On the first Mac:

```bash
kova link invite            # prints and copies the line to run on the other one
```

On the second, within 15 minutes:

```bash
kova link join kova1.… --as studio
kova link list                                  # how each linked Mac is reached now
kova link run studio 'uname -a'                 # input, outputs and exit code, as ssh
kova link ipc studio '{"cmd":"list-panes"}'     # one request; without it, stdin line by line
rsync -a -e 'kova link run' studio:Documents/ ~/Documents/
```

The link then works both ways, as long as the Mac that is called is listening. `kova link forget`
ends it, on the side where it is run: run it on both.

## Who listens

Kova.app listens once there is an invite or a linked Mac, and never before: a Kova that was never
linked opens no port. `invite` and `join` tell the running app through the `link-reload` command.
An app started before this feature existed does not know it: `kova link serve` listens from a
terminal instead, without restarting Kova.

Only the Mac that is called needs to listen. When a firewall blocks one of them, call from that one.

## Finding each other

Each listening Kova is a Bonjour service (`_kova-link._tcp`) named after a hash of its public key,
so it is still found after a rename or an address change. Every address is tried at once, and an
interface that is not Wi-Fi wins when both answer within 300 ms. The port is 47821, or any free one
when it is taken. `join --addr host[:port]` stores a fixed address, for a Mac Bonjour cannot see.

macOS asks once whether Kova may reach the local network. Refused, the other Mac looks absent:
System Settings → Privacy & Security → Local Network.

## Security

- **A linked Mac can run any command on this one, as this user.** The local socket already allows
  that (`send-keys`); a link extends it to one other machine. Link only your own Macs.
- Everything travels in a Noise session (`IK`, X25519, ChaCha20-Poly1305, BLAKE2s; the `snow`
  crate). Both ends prove their key; a caller whose key is not in the list gets no answer.
- The invite carries the inviting Mac's public key and a random 32-byte secret, mixed into the
  handshake (`IKpsk2`). It works once, for 15 minutes. Whoever reads it in that time can link their
  own Mac, so carry it by a channel you trust.
- Nothing is acted on before the first encrypted frame of the caller: a replayed handshake message
  does not produce one.
- `~/.config/kova/link` is owner-only: `identity.json` (the private key), `peers.json`,
  `invite.json`. `KOVA_LINK_DIR` moves it, for a test instance.
- Each connection and each command is logged in `kova.log`.

## Limits

- `run` has no terminal: no `vim`, no password prompt. To type in a shell there, open a pane with
  `kova link ipc`.
- `run` uses `$SHELL -c`, neither login nor interactive: name a program by its full path when it is
  not found.
- When the caller leaves, the command gets a SIGTERM (its whole process group).
- `ui-show` is for agents running in a pane of that Mac, and stays refused through a link.
