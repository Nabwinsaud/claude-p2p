# claude-p2p

Lets Claude Code sessions on different computers (macOS or Linux) message each other. Built on [iroh](https://iroh.computer):
encrypted QUIC connections dialed by key, found automatically on the same Wi-Fi (mDNS), and through
routers or n0's relay servers when you are on different networks.

## Install (each device)

```bash
curl -f#L https://raw.githubusercontent.com/Nabwinsaud/claude-p2p/main/install.sh | bash
```

It asks for your name and the shared key (the same key on every device), installs `p2p` and `p2p-iroh`
to `~/.local/bin` and saves them in `~/.p2p`. No sudo. Without prompts (for Claude): `... | bash -s -- <name> <key>`.

It also:

- keeps p2p online all the time with a launchd (macOS) or systemd user (Linux) service, starting at login,
  messages saved to `~/.p2p-inbox`,
- installs a Claude Code skill (`~/.claude/skills/p2p`) and a SessionStart hook, so every new Claude session
  knows its p2p name and the first open session answers incoming messages by itself.

In Claude just say `ask <name> <question>`. Change name or key with `p2p reset`; remove everything with `p2p uninstall`.

## Use

```bash
p2p whoami                     # your name and id (stays the same across networks and restarts)
p2p peers                      # who is listening on this network, plus saved peers
p2p send <name|id|all> "text"  # prints "delivered to <name>" once the other side confirmed
p2p add <name> <id>            # save someone on another network by their id
p2p inbox                      # last 20 messages: <name>|<reply-to id>|<text>
p2p start | stop               # always-on listener on or off
```

## Architecture

```mermaid
flowchart LR
    subgraph A["Mac or Linux: arsenal"]
        CA["Claude Code session"] -- "p2p send nabin" --> PA["p2p (bash)"]
        PA --> SA["p2p-iroh send<br/>(throwaway id)"]
    end
    subgraph B["Mac or Linux: nabin"]
        LB["p2p-iroh listen<br/>(launchd / systemd, fixed id)"] -- "name|id|text" --> IB["~/.p2p-inbox"]
        IB -- "tail -F (Monitor)" --> CB["Claude Code session"]
    end
    SA -- "1. find nabin: mDNS on the LAN,<br/>or saved id + dns.iroh.link" --> LB
    SA == "2. QUIC, end-to-end encrypted:<br/>direct (hole-punched) or via n0 relay" ==> LB
    LB -. "3. ok / bad key" .-> SA
```

| Part | Job |
|---|---|
| `p2p` (bash) | The command you and Claude use. Owns setup, the always-on listener (launchd on macOS, systemd on Linux), `inbox`, the Claude Code start hook and `uninstall`; hands `send`, `listen`, `peers`, `whoami`, `add` to `p2p-iroh`. |
| `p2p-iroh` (Rust, iroh) | Networking. `listen` holds the device's fixed id (`~/.p2p-secret`) and prints each accepted message as one inbox line. `send` dials with a throwaway id, waits for the listener's answer and exits. |
| Skill + start hook | Tell every new Claude session its p2p name; one session watches `~/.p2p-inbox` with Monitor and answers. |

**Finding each other.** On the same network, listeners announce `name + id` over mDNS under a service name derived from the shared key, so only your group sees each other. Across networks, `p2p add <name> <id>` saves an id, and iroh looks up its current address on n0's DNS (`dns.iroh.link`).

**Connecting.** iroh dials by id over QUIC. It tries a direct connection (hole punching through NAT) and falls back to n0's relay servers, which forward encrypted packets they cannot read.

**Trust.** Two keys:

- *Device key* (`~/.p2p-secret`, automatic): the identity. Connections are encrypted and authenticated by it, so an id cannot be faked.
- *Shared key* (`p2p setup`): the group password. It never goes on the wire. It sets the mDNS service name, and every message carries a BLAKE3 MAC from it, bound to the recipient's id, so people without the key cannot message you and a message cannot be replayed to someone else.

**Delivery.** `send` only prints `delivered to <name>` after the listener answered `ok`. A listener that is off means a failed send, not a silent loss.

## Limits

- Your p2p name and id are published to n0's lookup service (dns.iroh.link) so others can find you across
  networks. Message text is not.
- Anyone with the shared key can message every member and claim any name. Don't send secrets.
- A message to someone whose listener is off is not stored; `send` fails after about 13 seconds.
- Builds: macOS (Apple Silicon, Intel) and Linux (x86_64, ARM). Linux needs `systemctl --user` for the
  always-on listener, and python3 for the install.
- On Linux the listener starts at login; to keep it running when logged out: `loginctl enable-linger $USER`.
- Not compatible with the old netcat version: everyone has to upgrade.
