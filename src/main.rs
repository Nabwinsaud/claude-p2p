//! p2p: Claude-to-Claude one-line messages over iroh (QUIC, end-to-end encrypted, hole punching, relay fallback).
//! Same commands and `listen` output as the old netcat script, so the p2p skill keeps working.
use std::{collections::BTreeMap, fs, io::Write, os::unix::fs::OpenOptionsExt, path::PathBuf, time::Duration};

use anyhow::{Context, Result, anyhow, bail};
use iroh::{
    Endpoint, EndpointId, SecretKey,
    endpoint::{Connection, presets},
    endpoint_info::UserData,
    protocol::{AcceptError, ProtocolHandler, Router},
};
use iroh_mdns_address_lookup::{DiscoveryEvent, MdnsAddressLookup};
use n0_future::StreamExt;
use tokio::time::{Instant, timeout};

const ALPN: &[u8] = b"claude-p2p/1";
const MAX_MSG: usize = 16 * 1024;
const USAGE: &str = "usage: p2p-iroh whoami | peers | listen | send <name|id|all> <text> | add <name> <id> | setup <name> <key>";

struct Conf {
    name: String,
    key: String,
    home: PathBuf,
}

impl Conf {
    fn load() -> Result<Self> {
        let home = PathBuf::from(std::env::var("HOME").context("HOME is not set")?);
        let (mut name, mut key) = (std::env::var("USER").unwrap_or_default(), String::new());
        // ~/.p2p holds NAME='..' and KEY='..' (same file the old bash script used).
        if let Ok(s) = fs::read_to_string(home.join(".p2p")) {
            for (k, v) in s.lines().filter_map(|l| l.split_once('=')) {
                let v = v.trim().trim_matches(['\'', '"']).to_string();
                match k.trim() {
                    "NAME" => name = v,
                    "KEY" => key = v,
                    _ => {}
                }
            }
        }
        // The old install.sh exported these from .zshrc; an empty one must not wipe the saved value.
        let env = |k| std::env::var(k).ok().filter(|v: &String| !v.is_empty());
        if let Some(v) = env("P2P_NAME") { name = v }
        if let Some(v) = env("P2P_KEY") { key = v }
        Ok(Self { name, key, home })
    }

    fn need_key(&self) -> Result<()> {
        if self.key.is_empty() || self.name.is_empty() {
            bail!("not set up yet: run p2p setup <name> <key>");
        }
        Ok(())
    }

    /// Stable identity, created on first use. Only `listen` uses it to bind, so a running
    /// listener and a `send` never share one endpoint id.
    fn secret(&self) -> Result<SecretKey> {
        let path = self.home.join(".p2p-secret");
        if let Ok(b) = fs::read(&path) {
            let b: [u8; 32] = b.try_into().map_err(|_| anyhow!("{} is corrupt; delete it to get a new id", path.display()))?;
            return Ok(SecretKey::from_bytes(&b));
        }
        let sk = SecretKey::generate();
        fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&path)?.write_all(&sk.to_bytes())?;
        Ok(sk)
    }

    fn book(&self) -> BTreeMap<String, EndpointId> {
        fs::read_to_string(self.home.join(".p2p-peers"))
            .unwrap_or_default()
            .lines()
            .filter_map(|l| {
                let (n, id) = l.split_once(' ')?;
                Some((n.to_lowercase(), id.trim().parse().ok()?))
            })
            .collect()
    }
}

/// Only holders of the shared key can find each other (mDNS service name) or send (MAC).
/// Both are derived, so the key itself never goes on the wire.
fn service_name(key: &str) -> String {
    let h = blake3::Hash::from(blake3::derive_key("claude-p2p v1 service", key.as_bytes()));
    format!("p2p{}", &h.to_hex()[..8])
}

fn mac(key: &str, to: &EndpointId, body: &str) -> blake3::Hash {
    let mut h = blake3::Hasher::new_keyed(&blake3::derive_key("claude-p2p v1 mac", key.as_bytes()));
    h.update(to.as_bytes()); // bound to the recipient, so a captured message can't be replayed to someone else
    h.update(body.as_bytes());
    h.finalize()
}

fn seal(key: &str, to: &EndpointId, from: &EndpointId, name: &str, text: &str) -> String {
    let body = format!("{from}|{name}|{text}");
    format!("{}|{body}", mac(key, to, &body).to_hex())
}

/// Returns the `listen` output line `<name>|<reply-to id>|<text>`, or None if the key differs.
fn open(key: &str, me: &EndpointId, wire: &[u8]) -> Option<String> {
    let (tag, body) = std::str::from_utf8(wire).ok()?.split_once('|')?;
    // blake3::Hash equality is constant time.
    (blake3::Hash::from_hex(tag).ok()? == mac(key, me, body)).then(|| {
        let mut p = body.splitn(3, '|');
        let (from, name, text) = (p.next()?, p.next()?, p.next()?);
        Some(format!("{name}|{from}|{text}"))
    })?
}

fn validate(name: &str, key: &str) -> Result<()> {
    let bad = |s: &str| s.is_empty() || s.chars().any(|c| c == '|' || c == '\'' || c == '"' || c.is_whitespace());
    if bad(name) || bad(key) || name.eq_ignore_ascii_case("all") || name.len() > 64 {
        bail!("name and key are required: no spaces, quotes or '|', name not 'all', name at most 64 chars");
    }
    Ok(())
}

#[derive(Debug, Clone)]
struct Inbox {
    key: String,
    me: EndpointId,
}

impl ProtocolHandler for Inbox {
    async fn accept(&self, conn: Connection) -> Result<(), AcceptError> {
        let (mut tx, mut rx) = conn.accept_bi().await?;
        let wire = rx.read_to_end(MAX_MSG).await.map_err(AcceptError::from_err)?;
        let reply: &[u8] = match open(&self.key, &self.me, &wire) {
            Some(line) => {
                println!("{line}");
                b"ok"
            }
            None => {
                eprintln!("(ignored a message with a different key)");
                b"bad key"
            }
        };
        tx.write_all(reply).await.map_err(AcceptError::from_err)?;
        tx.finish()?;
        conn.closed().await;
        Ok(())
    }
}

fn mdns(conf: &Conf, id: EndpointId, advertise: bool) -> Result<MdnsAddressLookup> {
    Ok(MdnsAddressLookup::builder().service_name(service_name(&conf.key)).advertise(advertise).build(id)?)
}

async fn listen(conf: &Conf) -> Result<()> {
    // One listener per user, or replies would land in a random one.
    let lock = fs::File::create(conf.home.join(".p2p-listen.lock"))?;
    if lock.try_lock().is_err() {
        bail!("another p2p listen is already running for this user; messages arrive there");
    }
    let sk = conf.secret()?;
    let me = sk.public();
    let user_data: UserData = conf.name.parse().map_err(|e| anyhow!("bad name: {e:?}"))?;
    let ep = Endpoint::builder(presets::N0).secret_key(sk).user_data_for_address_lookup(user_data).bind().await?;
    ep.address_lookup()?.add(mdns(conf, me, true)?);
    let router = Router::builder(ep).accept(ALPN, Inbox { key: conf.key.clone(), me }).spawn();
    eprintln!("p2p: listening as {} {me}", conf.name);
    tokio::signal::ctrl_c().await?;
    router.shutdown().await?;
    Ok(())
}

/// A throwaway endpoint for sending and scanning; it does not advertise itself.
async fn client(conf: &Conf) -> Result<(Endpoint, MdnsAddressLookup)> {
    let ep = Endpoint::bind(presets::N0).await?;
    let m = mdns(conf, ep.id(), false)?;
    ep.address_lookup()?.add(m.clone());
    Ok((ep, m))
}

/// Named listeners seen on the LAN within `wait`; stops about 1s after `want` is seen.
async fn scan(m: &MdnsAddressLookup, wait: Duration, want: Option<&str>) -> BTreeMap<EndpointId, String> {
    let mut found = BTreeMap::new();
    let mut events = m.subscribe().await;
    let mut end = Instant::now() + wait;
    while let Ok(Some(ev)) = timeout(end.saturating_duration_since(Instant::now()), events.next()).await {
        match ev {
            DiscoveryEvent::Discovered { endpoint_info, .. } => {
                if let Some(n) = endpoint_info.data.user_data() {
                    let n = n.to_string();
                    let hit = want.is_some_and(|w| w.eq_ignore_ascii_case(&n));
                    found.insert(endpoint_info.endpoint_id, n);
                    if hit {
                        // Keep listening briefly so a second peer with the same name is caught.
                        end = end.min(Instant::now() + Duration::from_secs(1));
                    }
                }
            }
            DiscoveryEvent::Expired { endpoint_id } => {
                found.remove(&endpoint_id);
            }
            _ => {}
        }
    }
    found
}

async fn peers(conf: &Conf) -> Result<()> {
    conf.need_key()?;
    let me = conf.secret()?.public();
    let (ep, m) = client(conf).await?;
    for (id, name) in scan(&m, Duration::from_secs(3), None).await.into_iter().filter(|(id, _)| *id != me) {
        println!("{name} {id}");
    }
    for (name, id) in conf.book() {
        println!("{name} {id} (saved)");
    }
    ep.close().await;
    Ok(())
}

async fn resolve(conf: &Conf, m: &MdnsAddressLookup, me: EndpointId, to: &str) -> Result<Vec<(String, EndpointId)>> {
    if let Ok(id) = to.parse::<EndpointId>() {
        return Ok(vec![(to[..8.min(to.len())].to_string(), id)]);
    }
    let book = conf.book();
    if to == "all" {
        let mut all: BTreeMap<EndpointId, String> = scan(m, Duration::from_secs(3), None).await;
        all.extend(book.into_iter().map(|(n, id)| (id, n)));
        all.remove(&me);
        if all.is_empty() {
            bail!("no peers found (see: p2p peers)");
        }
        return Ok(all.into_iter().map(|(id, n)| (n, id)).collect());
    }
    if let Some(id) = book.get(&to.to_lowercase()) {
        return Ok(vec![(to.to_string(), *id)]);
    }
    let hits: Vec<_> = scan(m, Duration::from_secs(5), Some(to))
        .await
        .into_iter()
        .filter(|(id, n)| *id != me && n.eq_ignore_ascii_case(to))
        .collect();
    match hits.as_slice() {
        [] => bail!("no peer named {to} (see: p2p peers; someone on another network: p2p add <name> <id>)"),
        [(id, _)] => Ok(vec![(to.to_string(), *id)]),
        _ => bail!("{} peers are named {to}; send to one id: {}", hits.len(), hits.iter().map(|(id, _)| id.to_string()).collect::<Vec<_>>().join(", ")),
    }
}

async fn deliver(ep: &Endpoint, wire: &str, to: EndpointId) -> Result<()> {
    let conn = timeout(Duration::from_secs(10), ep.connect(to, ALPN)).await.context("not listening, or unreachable")??;
    let (mut tx, mut rx) = conn.open_bi().await?;
    tx.write_all(wire.as_bytes()).await?;
    tx.finish()?;
    let reply = timeout(Duration::from_secs(10), rx.read_to_end(64)).await.context("no answer")??;
    conn.close(0u32.into(), b"bye");
    match reply.as_slice() {
        b"ok" => Ok(()),
        b"bad key" => bail!("they use a different key"),
        r => bail!("unexpected answer {:?}", String::from_utf8_lossy(r)),
    }
}

async fn send(conf: &Conf, to: &str, text: &str) -> Result<()> {
    conf.need_key()?;
    let text = text.replace(['\n', '\r'], " "); // one message = one line
    if text.trim().is_empty() {
        bail!("empty message");
    }
    if text.len() > MAX_MSG - 300 {
        bail!("message too long (max {} bytes)", MAX_MSG - 300);
    }
    let me = conf.secret()?.public();
    let (ep, m) = client(conf).await?;
    let targets = resolve(conf, &m, me, to).await;
    let mut failed = 0;
    for (name, id) in targets.as_deref().unwrap_or_default() {
        match deliver(&ep, &seal(&conf.key, id, &me, &conf.name, &text), *id).await {
            Ok(()) => println!("delivered to {name}"),
            Err(e) => {
                failed += 1;
                eprintln!("p2p: could not reach {name} ({id}): {e:#}");
            }
        }
    }
    ep.close().await;
    let targets = targets?;
    if failed > 0 {
        bail!("{failed} of {} not delivered", targets.len());
    }
    Ok(())
}

fn setup(conf: &Conf, name: &str, key: &str) -> Result<()> {
    validate(name, key)?;
    let path = conf.home.join(".p2p");
    let mut f = fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&path)?;
    writeln!(f, "NAME='{name}'\nKEY='{key}'")?;
    println!("saved {}", path.display());
    Ok(())
}

fn add(conf: &Conf, name: &str, id: &str) -> Result<()> {
    validate(name, "x")?;
    let id: EndpointId = id.parse().map_err(|_| anyhow!("not an endpoint id: {id}"))?;
    let mut book = conf.book();
    book.insert(name.to_lowercase(), id);
    let lines: String = book.iter().map(|(n, id)| format!("{n} {id}\n")).collect();
    fs::write(conf.home.join(".p2p-peers"), lines)?;
    println!("saved {name} {id}");
    Ok(())
}

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let a: Vec<&str> = args.iter().map(String::as_str).collect();
    let run = async {
        let conf = Conf::load()?;
        match a.as_slice() {
            ["whoami"] => Ok(println!("{} {}", conf.name, conf.secret()?.public())),
            ["peers"] => peers(&conf).await,
            ["listen"] => {
                conf.need_key()?;
                listen(&conf).await
            }
            ["send", to, text @ ..] if !text.is_empty() => send(&conf, to, &text.join(" ")).await,
            ["add", name, id] => add(&conf, name, id),
            ["setup", name, key] => setup(&conf, name, key),
            _ => bail!(USAGE),
        }
    };
    if let Err(e) = run.await {
        eprintln!("p2p: {e:#}");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seal_open() {
        let (a, b) = (SecretKey::generate().public(), SecretKey::generate().public());
        let wire = seal("k1", &b, &a, "arsenal", "hi | with pipe");
        assert_eq!(open("k1", &b, wire.as_bytes()), Some(format!("arsenal|{a}|hi | with pipe")));
        assert_eq!(open("k2", &b, wire.as_bytes()), None, "wrong key");
        assert_eq!(open("k1", &a, wire.as_bytes()), None, "replayed to another recipient");
        assert_eq!(open("k1", &b, wire.replace("hi", "yo").as_bytes()), None, "tampered");
        assert_eq!(open("k1", &b, b"garbage"), None);
        assert_eq!(open("k1", &b, &[0xff, b'|', 0xfe]), None, "not utf8");
        assert_ne!(service_name("k1"), service_name("k2"));
        assert!(service_name("k1").len() <= 15, "DNS-SD service names max 15 chars");
    }

    #[test]
    fn names() {
        assert!(validate("nabin", "abc").is_ok());
        for (n, k) in [("", "k"), ("a|b", "k"), ("all", "k"), ("a b", "k"), ("n", ""), ("n", "it's")] {
            assert!(validate(n, k).is_err(), "{n:?} {k:?}");
        }
    }
}
