//! Iroh networking: the node's p2p endpoint and sync-frame IO.
//!
//! Every node owns one iroh endpoint under a persistent **node key** - the node's transport
//! identity, deliberately a different animal from any identity key (the protocol never treats a
//! signature from one as valid in the other's role; see PROJECT_PLAN, Signature domains).
//!
//! The discovery mode picks iroh's preset ([`build_endpoint`]). Mainline, the public network,
//! runs `presets::N0`: relays and iroh's own discovery, so dial-by-id works anywhere. Every other
//! mode runs `presets::Minimal`, with no external infrastructure, and reaches peers by the
//! addresses in its own directory and in add-a-node codes.

use anyhow::{anyhow, Context, Result};
use iroh::endpoint::{presets, Connection, RecvStream, SendStream};
use iroh::{Endpoint, EndpointAddr, SecretKey};
use ringtome_proto::sync::{SyncMessage, MAX_SYNC_FRAME_BYTES, SYNC_ALPN};

use crate::keystore::Keystore;

const NODE_KEY_NAME: &str = "node_iroh";

/// Every ALPN this node speaks, each with the short house name the test gate refuses it by
/// (`/test/unplug`). **One table, deliberately**: `build_endpoint` advertises exactly these and
/// [`Unplugged`] gates exactly these, and two lists of ALPNs would drift the day a sixth protocol
/// lands - leaving a gate that silently no longer covers the whole surface it claims to.
///
/// The names are spelled out rather than derived from the wire strings: the wire string is a
/// format (frozen on ship day), the short name is a test API, and they should be free to differ.
pub const ALPNS: [(&str, &[u8]); 6] = [
    ("sync", SYNC_ALPN),
    ("blob", crate::files::BLOB_ALPN),
    ("adopt", crate::net::adopt::ADOPT_ALPN),
    ("deliver", ringtome_proto::deliver::DELIVER_ALPN),
    ("fragment", ringtome_proto::fragment::FRAGMENT_ALPN),
    // Rooms' live lane (CHAT.md, ruling 5): iroh-gossip's own protocol, one topic per room.
    ("gossip", iroh_gossip::ALPN),
];

/// The short house name for a wire ALPN; `None` for an ALPN this node does not speak (which the
/// endpoint cannot negotiate, since it advertises [`ALPNS`] and nothing else).
pub fn alpn_name(alpn: &[u8]) -> Option<&'static str> {
    ALPNS.iter().find(|(_, wire)| *wire == alpn).map(|(name, _)| *name)
}

/// Resolve a caller's spelling to the table's OWN `&'static str`, or `None` if this node speaks no
/// such protocol. Two jobs in one lookup: it turns a `/test/unplug` typo into a 400 rather than a
/// gate that quietly refuses nothing, and it means [`Refusals`] can only ever hold names that are
/// in [`ALPNS`] - there is no way to spell a refusal the accept loop will not recognise.
pub fn alpn_named(name: &str) -> Option<&'static str> {
    ALPNS.iter().find(|(house, _)| *house == name).map(|(house, _)| *house)
}

/// The test-only transport gate: which ALPNs this node is refusing right now, in which direction.
/// A cheaply-cloneable handle onto one shared truth (`AppState::unplugged`, and a clone held by
/// [`crate::files::FileStore`] so its own dials obey the same switch).
///
/// **Why it exists.** The integration suite needs to simulate a partition, and the shared four-node
/// rig cannot have nodes killed mid-run without breaking every other spec (NEXT_STEPS: the
/// rebroadcast node-death test). Unplugging is also the *sharper* instrument for most of those
/// tests - "this reader needed nobody" is a stronger claim than "the other processes had exited",
/// and it leaves the unplugged node's HTTP surface up so a test can still interrogate it.
///
/// **Why it is safe.** Two locks, because a node that silently stops talking to its peers while
/// `/health` stays green is about the worst thing this codebase could ship by accident:
///   1. the only caller that can arm it is `/test/unplug`, a route not *mounted* unless
///      `RINGTOME_LOCAL_TEST` is set (see [`crate::test_endpoints`]);
///   2. [`Unplugged::arm`] itself refuses in any other mode, so a future caller reaching for it
///      outside local test gets nothing.
///
/// A default-constructed handle refuses nothing, which is every real node's state forever.
///
/// **What it does not do.** It gates the *transport*, not the directory: an unplugged node still
/// resolves serving records and still knows where its peers live. A test that needs a node to
/// *forget* its peers wants different scissors. It also does not gate HTTP - `/health`, the API and
/// the SQL passthrough all keep answering, which is the point.
///
/// **The failure mode is a fast refusal, not silence.** Inbound, the connection is closed right
/// after the handshake; outbound, the dial never happens. A real partition usually looks like a
/// *timeout*, and iroh does offer the higher-fidelity door for that (`Incoming::ignore`, which
/// answers no packet at all) - but it can only be used before the handshake, i.e. before the ALPN
/// is known, so it cannot do per-ALPN work; and every test using it would pay a dial timeout in
/// wall-clock. Deterministic and fast beats realistic and slow here. If a code path ever needs the
/// timeout shape specifically, `Incoming::ignore` is the door, and it wants its own mode rather
/// than a change to this one.
#[derive(Clone, Default)]
pub struct Unplugged(std::sync::Arc<std::sync::Mutex<Refusals>>);

/// House ALPN names, by direction. Empty sets - the default - mean "plugged in".
#[derive(Clone, Default, Debug, PartialEq, Eq)]
pub struct Refusals {
    pub inbound: std::collections::BTreeSet<&'static str>,
    pub outbound: std::collections::BTreeSet<&'static str>,
}

impl Unplugged {
    /// Replace the whole refusal set. **The call is the entire state** - nothing is merged with what
    /// a previous call left behind - so a test never has to reason backwards about what darkened a
    /// node. Passing an empty [`Refusals`] plugs the node back in.
    ///
    /// Refuses outside local-test mode; see the type doc for why that second lock is here at all.
    pub fn arm(&self, config: &crate::config::Config, refusals: Refusals) -> Result<()> {
        if !config.local_test {
            return Err(anyhow!(
                "the transport gate is a local-test affordance; this node is not in local-test mode"
            ));
        }
        *self.0.lock().expect("unplug gate poisoned") = refusals;
        Ok(())
    }

    /// What is refused right now, for `/test/unplug`'s answer and for diagnosing a rig that a dead
    /// spec left unplugged.
    pub fn refusals(&self) -> Refusals {
        self.0.lock().expect("unplug gate poisoned").clone()
    }

    /// Refuse an inbound connection on this ALPN? Called once per accepted connection, and again
    /// at a sync exchange's first frame, for a connection accepted just before the gate armed.
    pub fn refuses_inbound(&self, alpn: &[u8]) -> bool {
        match alpn_name(alpn) {
            Some(name) => self.0.lock().expect("unplug gate poisoned").inbound.contains(name),
            None => false,
        }
    }

    /// Refuse to dial on this ALPN? Called once per outbound connection, from [`dial`].
    pub fn refuses_outbound(&self, alpn: &[u8]) -> bool {
        match alpn_name(alpn) {
            Some(name) => self.0.lock().expect("unplug gate poisoned").outbound.contains(name),
            None => false,
        }
    }
}

/// **Every outbound connection in the node goes through here**, which is what makes the test gate
/// total rather than approximate: five protocol callers plus the blob store's two. A dial that
/// bypassed this would leave `/test/unplug` quietly half-true, so
/// `node/tests/conventions.rs::every_outbound_dial_goes_through_the_gate` fails the build if
/// `endpoint.connect` is called anywhere else.
///
/// The error is deliberately plain-worded: it lands in a test's log when the gate is the reason
/// nothing happened, and "unplugged" beats a QUIC timeout for saying so.
pub async fn dial(
    unplugged: &Unplugged,
    endpoint: &Endpoint,
    addr: EndpointAddr,
    alpn: &'static [u8],
) -> Result<Connection> {
    if unplugged.refuses_outbound(alpn) {
        return Err(anyhow!(
            "unplugged: this node is refusing to dial on the {} protocol",
            alpn_name(alpn).unwrap_or("unknown")
        ));
    }
    // Nothing to dial by but the id, and discovery may come back empty (scratch's DHT publishing
    // timing out, 2026-10-07): add where this computer last reached it, if anywhere.
    let addr = if addr.is_empty() {
        let known = remembered(&addr.id);
        if known.is_empty() {
            addr
        } else {
            addr.with_addrs(known)
        }
    } else {
        addr
    };
    let id = addr.id;
    // A node this node's moderation refuses is never dialled (moderation.rs).
    if crate::moderation::refuses_node(id.as_bytes()) {
        return Err(anyhow!("{} is refused by this node's moderation lists", id.fmt_short()));
    }
    if let Some(left) = dark_for(&id) {
        return Err(anyhow!(
            "{} didn't answer a moment ago; not asking again for {}s",
            id.fmt_short(),
            left.as_secs().max(1)
        ));
    }
    let connect = endpoint.connect(addr, alpn);
    let started = std::time::Instant::now();
    let limit = dial_ceiling().or(dark_window().map(|_| CONNECT_DEADLINE));
    let conn = match limit {
        Some(limit) => match tokio::time::timeout(limit, connect).await {
            Ok(conn) => conn.map_err(|e| anyhow!("{e}")),
            Err(_) => Err(anyhow!(
                "dial timed out after {}ms on the {} protocol",
                limit.as_millis(),
                alpn_name(alpn).unwrap_or("unknown")
            )),
        },
        None => connect.await.map_err(|e| anyhow!("{e}")),
    };
    // The machine table (plans/NETWORK.md) hears every outcome, in memory, as the dark book does.
    let lane = alpn_name(alpn).unwrap_or("unknown");
    match conn {
        Ok(conn) => {
            remember(&conn);
            crate::machines::connected(
                &id.to_string(),
                lane,
                started.elapsed().as_secs_f64() * 1000.0,
            );
            Ok(conn)
        }
        Err(e) => {
            went_dark(&id);
            crate::machines::failed(&id.to_string(), lane, &format!("{e:#}"));
            Err(e)
        }
    }
}

/// Computers that didn't answer, and until when not to ask again (plans/CACHE.md, Stage 3).
/// Every dial comes through `dial`, and before this it remembered only the computers that
/// answered: a sleeping laptop was dialled once a persona, once a pass, once a document, each
/// time until a timeout - anti-entropy's 120 s passes on the live server, fragment revalidation's
/// 42 s (2026-10-13). A connect that fails marks it dark for a minute, doubling to ten; any
/// connection that works, either way, clears it (`remember`); "sync now" clears them all. Only
/// ever delays a dial - a push that reaches no one stays dirty and retries, and anti-entropy
/// samples again.
type DarkBook = std::collections::HashMap<iroh::PublicKey, (std::time::Instant, u32)>;
static DARK: std::sync::LazyLock<std::sync::Mutex<DarkBook>> =
    std::sync::LazyLock::new(Default::default);

/// How long a connect may take before it counts as not answering - under the shortest whole
/// timeout a caller wraps a dial in (`idface::FETCH_TIMEOUT`, 8 s), so the dial sees its own
/// failure rather than being dropped before it can.
const CONNECT_DEADLINE: std::time::Duration = std::time::Duration::from_secs(6);
/// The longest a computer stays dark.
const DARK_MAX: std::time::Duration = std::time::Duration::from_secs(10 * 60);

/// The first dark window: a minute; none on a test rig, whose nodes stop and start under the
/// claims - unless `RINGTOME_TEST_DARK_MS` asks for one.
fn dark_window() -> Option<std::time::Duration> {
    static WINDOW: std::sync::OnceLock<Option<std::time::Duration>> = std::sync::OnceLock::new();
    *WINDOW.get_or_init(|| {
        if let Some(ms) = std::env::var("RINGTOME_TEST_DARK_MS").ok().and_then(|v| v.parse().ok()) {
            return (ms > 0).then(|| std::time::Duration::from_millis(ms));
        }
        let local_test =
            matches!(std::env::var("RINGTOME_LOCAL_TEST").as_deref(), Ok("1") | Ok("true"));
        (!local_test).then(|| std::time::Duration::from_secs(60))
    })
}

/// How much longer the machine at `endpoint` is dark, if it is: the Network page's "dark until".
pub fn dark_left(endpoint: &str) -> Option<std::time::Duration> {
    dark_for(&endpoint.parse::<iroh::PublicKey>().ok()?)
}

/// How much longer `id` is dark, if it is.
fn dark_for(id: &iroh::PublicKey) -> Option<std::time::Duration> {
    let book = DARK.lock().ok()?;
    let (until, _) = book.get(id)?;
    until.checked_duration_since(std::time::Instant::now())
}

/// `id` didn't answer: dark for the window, doubled for each time in a row.
fn went_dark(id: &iroh::PublicKey) {
    let Some(window) = dark_window() else { return };
    if let Ok(mut book) = DARK.lock() {
        let strikes = book.get(id).map_or(0, |(_, s)| *s).saturating_add(1);
        let span = dark_span(window, strikes);
        book.insert(*id, (std::time::Instant::now() + span, strikes));
        tracing::debug!(endpoint = %id.fmt_short(), strikes, secs = span.as_secs(), "a computer went dark");
    }
}

/// How long the `strikes`th time in a row keeps a computer dark: the window, doubled each time,
/// never past `DARK_MAX`.
fn dark_span(window: std::time::Duration, strikes: u32) -> std::time::Duration {
    window.saturating_mul(1 << strikes.saturating_sub(1).min(10)).min(DARK_MAX)
}

/// Boot (machines.rs): the machines whose last word before the restart was a failure start dark
/// for one window, as if they had just failed once - so a restart doesn't dial every sleeping
/// laptop again at once.
pub fn dark_at_boot(endpoints: &[String]) {
    let Some(window) = dark_window() else { return };
    let Ok(mut book) = DARK.lock() else { return };
    for e in endpoints {
        if let Ok(id) = e.parse::<iroh::PublicKey>() {
            book.entry(id).or_insert((std::time::Instant::now() + window, 1));
        }
    }
}

/// Every dark mark gone - "sync now" means now.
pub fn forget_dark() {
    if let Ok(mut book) = DARK.lock() {
        book.clear();
    }
}

/// Where each computer was last reached, either way (plans/SYNC_STATUS.md, step 7): the paths of
/// every connection made to it or from it - its addresses, and the relay it sat behind. A dial
/// with nothing but an id adds them (`dial`), so a computer this one has talked to stays
/// reachable when discovery can't find it: the 2026-10-07 migration's bodies never came because
/// the new computer could only ask discovery for the server, and the server's records weren't
/// there - though the two had been talking all afternoon. Kept a day, in memory: addresses are
/// still discovery's business, and this is only what recently worked.
/// Each computer's paths at its last connection, and when.
type AddressBook =
    std::collections::HashMap<iroh::PublicKey, (Vec<iroh::TransportAddr>, std::time::Instant)>;
static REACHED_AT: std::sync::LazyLock<std::sync::Mutex<AddressBook>> =
    std::sync::LazyLock::new(Default::default);

/// How long a remembered address is offered.
const REMEMBER_FOR: std::time::Duration = std::time::Duration::from_secs(24 * 60 * 60);

/// Note where this connection's other side was reached - and that it answered.
pub fn remember(conn: &Connection) {
    answered(conn);
    let addrs: Vec<iroh::TransportAddr> = conn
        .paths()
        .iter()
        .map(|path| path.remote_addr().clone())
        .filter(|a| matches!(a, iroh::TransportAddr::Ip(_) | iroh::TransportAddr::Relay(_)))
        .collect();
    if addrs.is_empty() {
        return;
    }
    if let Ok(mut book) = REACHED_AT.lock() {
        book.insert(conn.remote_id(), (addrs, std::time::Instant::now()));
    }
}

/// A connection with `conn`'s other side worked, either way: it isn't dark.
fn answered(conn: &Connection) {
    if let Ok(mut book) = DARK.lock() {
        book.remove(&conn.remote_id());
    }
}

/// Where `id` was last reached, while that is recent enough to offer.
pub fn remembered(id: &iroh::PublicKey) -> Vec<iroh::TransportAddr> {
    REACHED_AT
        .lock()
        .ok()
        .and_then(|book| {
            book.get(id).filter(|(_, at)| at.elapsed() < REMEMBER_FOR).map(|(a, _)| a.clone())
        })
        .unwrap_or_default()
}

/// Test-mode ceiling on CONNECT alone, exchange ceilings untouched. On a test rig the other
/// side of a dial is either on this machine (answers in ms) or not going to answer at all -
/// and QUIC is UDP, so "not going to answer" is silence, not refusal: a killed node or a
/// stale endpoint id waits out the full handshake ladder even on loopback (the 2026-08-21
/// garbage-dial physics). Production keeps its patience: unset means no ceiling, and only the
/// test recipes set it. The whole-exchange timeouts at the call sites stay as they are
/// because a same-machine peer can still be CPU-starved into finishing slowly (five rig nodes
/// on four CI vCPUs) - there-or-not applies to connecting, not to completing.
/// Env read once (the `files::recent_grace` idiom, hoisted to a static because this is on
/// every dial's path).
fn dial_ceiling() -> Option<std::time::Duration> {
    static CEILING: std::sync::OnceLock<Option<std::time::Duration>> = std::sync::OnceLock::new();
    *CEILING.get_or_init(|| {
        std::env::var("RINGTOME_TEST_DIAL_TIMEOUT_MS")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .map(std::time::Duration::from_millis)
    })
}

/// Load (or first-boot-generate) the node's iroh secret key, sealed at rest like every other
/// key. A key file that exists but fails to open is a hard error - silently regenerating would
/// silently change the node's network identity.
fn load_or_create_node_key(keystore: &Keystore) -> Result<SecretKey> {
    if keystore.contains(NODE_KEY_NAME) {
        let bytes = keystore
            .load_key(NODE_KEY_NAME, NODE_KEY_NAME.as_bytes())
            .context("opening node key")?;
        let arr: [u8; 32] =
            bytes.as_slice().try_into().map_err(|_| anyhow!("node key has wrong length"))?;
        Ok(SecretKey::from_bytes(&arr))
    } else {
        let secret = SecretKey::generate();
        keystore
            .store(NODE_KEY_NAME, &secret.to_bytes(), NODE_KEY_NAME.as_bytes())
            .context("sealing node key")?;
        tracing::info!(endpoint_id = %secret.public(), "generated new iroh node key");
        Ok(secret)
    }
}

/// Bind the node's iroh endpoint with the sync ALPN. The discovery mode picks the preset:
/// mainline gets `N0` (relays + iroh's own pkarr/DNS discovery, so dial-by-id works globally);
/// everything else gets `Minimal` (no external infrastructure; addresses come from our own
/// directory or from adoption codes).
pub async fn build_endpoint(
    keystore: &Keystore,
    mode: &crate::net::discovery::DiscoveryMode,
    p2p_port: Option<u16>,
) -> Result<Endpoint> {
    let secret = load_or_create_node_key(keystore)?;
    let mut builder = match mode {
        crate::net::discovery::DiscoveryMode::Mainline => Endpoint::builder(presets::N0),
        _ => Endpoint::builder(presets::Minimal),
    };
    // A fixed port (`RINGTOME_P2P_PORT`, config.rs) replaces iroh's own default sockets - every
    // interface, a port the OS picks - with the same sockets on a known port, so a container
    // can publish it and a firewall can open it. IPv4 is required: a taken port fails the boot
    // loudly rather than quietly listening somewhere nobody forwarded. IPv6 may fail, exactly as
    // iroh's own default is allowed to on a host without it.
    if let Some(port) = p2p_port {
        builder = builder
            .clear_ip_transports()
            .bind_addr(std::net::SocketAddr::from(([0, 0, 0, 0], port)))
            .map_err(|e| anyhow!("the P2P port {port} (IPv4): {e}"))?
            .bind_addr_with_opts(
                std::net::SocketAddr::from((std::net::Ipv6Addr::UNSPECIFIED, port)),
                iroh::endpoint::BindOpts::default().set_is_required(false),
            )
            .map_err(|e| anyhow!("the P2P port {port} (IPv6): {e}"))?;
    }
    // Transport limits set by us, not left to the library (PROJECT_PLAN's Peeks, ruling 14): a connection
    // that goes quiet is gone in thirty seconds, a keep-alive keeps a long validate from
    // reading as quiet, and one connection may not fan out into unbounded streams.
    let transport = iroh::endpoint::QuicTransportConfig::builder()
        .max_idle_timeout(Some(
            std::time::Duration::from_secs(30)
                .try_into()
                .map_err(|e| anyhow!("idle timeout: {e}"))?,
        ))
        .keep_alive_interval(std::time::Duration::from_secs(10))
        .max_concurrent_bidi_streams(iroh::endpoint::VarInt::from(16u32))
        .build();
    let endpoint = builder
        .secret_key(secret)
        .transport_config(transport)
        .alpns(ALPNS.iter().map(|(_, wire)| wire.to_vec()).collect())
        .bind()
        .await
        .map_err(|e| anyhow!("binding iroh endpoint: {e}"))?;
    tracing::info!(
        endpoint_id = %endpoint.id(),
        sockets = ?endpoint.bound_sockets(),
        "iroh endpoint online"
    );
    Ok(endpoint)
}

/// Connectable addresses for this endpoint: discovered direct addresses, plus bound sockets
/// with unspecified IPs rewritten to loopback (good enough for same-host use; real discovery
/// supersedes this).
pub fn addr_strings(endpoint: &Endpoint) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for ta in &endpoint.addr().addrs {
        if let iroh::TransportAddr::Ip(sock) = ta {
            out.push(sock.to_string());
        }
    }
    for mut sock in endpoint.bound_sockets() {
        if sock.ip().is_unspecified() {
            sock.set_ip(std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST));
        }
        let s = sock.to_string();
        if !out.contains(&s) {
            out.push(s);
        }
    }
    out
}

/// Accept loop: one task per incoming connection, routed by negotiated ALPN - the blob ALPN goes
/// to iroh-blobs' handler, everything else (i.e. the sync ALPN, the only other one we advertise)
/// to the sync engine's serve path.
pub fn spawn_accept_loop(endpoint: Endpoint, state: crate::AppState) {
    // One blobs handler for the endpoint's lifetime, cloned cheaply into each connection task.
    let blobs = state.files.protocol();
    tokio::spawn(async move {
        while let Some(incoming) = endpoint.accept().await {
            let state = state.clone();
            let blobs = blobs.clone();
            tokio::spawn(async move {
                match incoming.await {
                    Ok(conn) => {
                        let remote = conn.remote_id();
                        // A node this node's moderation refuses is never answered
                        // (moderation.rs), before admission or any dispatch.
                        if crate::moderation::refuses_node(remote.as_bytes()) {
                            conn.close(2u8.into(), b"refused");
                            return;
                        }
                        // Admission (PROJECT_PLAN's Peeks, ruling 14), before any dispatch so it covers every
                        // ALPN: over a ceiling the connection is closed now, never parked. The
                        // blob ALPN is proven at birth - hash-capability over public bytes; the
                        // rest start unproven and the sync serve promotes its own once the
                        // consent gate passes. A peer this node has dialed and been answered by
                        // is known: proven, and seated from a reserve strangers can't fill
                        // (`net::admission`). The permit lives as long as the task.
                        let known = crate::machines::answered_us(&remote.to_string());
                        let Some(mut permit) = state.admission.try_admit(
                            *remote.as_bytes(),
                            conn.alpn() == crate::files::BLOB_ALPN,
                            known,
                        ) else {
                            tracing::info!(
                                %remote,
                                alpn = alpn_name(conn.alpn()).unwrap_or("unknown"),
                                "admission: refusing an inbound connection at the ceiling"
                            );
                            // The busy referral (plans/CROWD.md, ruling 3): the refused is
                            // told where else its persona is held, in the close itself - no
                            // seat, and one cached lookup.
                            conn.close(1u8.into(), &crate::crowd::busy_reason(&state).await);
                            return;
                        };
                        // The inbound half of the test gate, before any dispatch, so it covers
                        // every ALPN by construction rather than per handler (see `Unplugged`).
                        if state.unplugged.refuses_inbound(conn.alpn()) {
                            tracing::info!(
                                %remote,
                                alpn = alpn_name(conn.alpn()).unwrap_or("unknown"),
                                "unplugged: refusing an inbound connection"
                            );
                            conn.close(0u32.into(), b"unplugged");
                            return;
                        }
                        // Where it came from: this computer can then reach it back, even when
                        // discovery can't (`remember`). Only once it has a seat: a flood of
                        // fresh keys, refused at the gate, used to grow both books anyway.
                        remember(&conn);
                        crate::machines::dialed_in(
                            &remote.to_string(),
                            alpn_name(conn.alpn()).unwrap_or("unknown"),
                        );
                        // The doors below each hold a seat for as long as they run, so each
                        // has a bound on that (security pass, 2026-10-21): a peer that said
                        // nothing, or never read the answer, held one forever - our own
                        // keep-alive kept QUIC's idle timeout from ever firing.
                        if conn.alpn() == crate::files::BLOB_ALPN {
                            tokio::select! {
                                served = iroh::protocol::ProtocolHandler::accept(&blobs, conn.clone()) => {
                                    if let Err(e) = served {
                                        tracing::warn!(%remote, "blob connection ended with error: {e}");
                                    }
                                }
                                () = close_when_idle(&conn, BLOB_IDLE) => {}
                            }
                        } else if conn.alpn() == crate::net::adopt::ADOPT_ALPN {
                            let wall = state.admission.limits().exchange_wall_clock;
                            match tokio::time::timeout(wall, crate::net::adopt::serve(conn, state))
                                .await
                            {
                                Ok(Err(e)) => {
                                    tracing::warn!(%remote, "adopt connection ended with error: {e:#}")
                                }
                                Err(_) => {
                                    tracing::info!(%remote, "adopt connection outran its wall clock")
                                }
                                Ok(Ok(())) => {}
                            }
                        } else if conn.alpn() == ringtome_proto::deliver::DELIVER_ALPN {
                            match tokio::time::timeout(
                                ONE_SHOT_WALL,
                                crate::net::deliver::serve(conn, state),
                            )
                            .await
                            {
                                Ok(Err(e)) => {
                                    tracing::warn!(%remote, "delivery connection ended with error: {e:#}")
                                }
                                Err(_) => {
                                    tracing::info!(%remote, "delivery connection outran its wall clock")
                                }
                                Ok(Ok(())) => {}
                            }
                        } else if conn.alpn() == ringtome_proto::fragment::FRAGMENT_ALPN {
                            match tokio::time::timeout(
                                ONE_SHOT_WALL,
                                crate::net::fragment::serve(conn, state),
                            )
                            .await
                            {
                                Ok(Err(e)) => {
                                    tracing::warn!(%remote, "fragment connection ended with error: {e:#}")
                                }
                                Err(_) => {
                                    tracing::info!(%remote, "fragment connection outran its wall clock")
                                }
                                Ok(Ok(())) => {}
                            }
                        } else if conn.alpn() == iroh_gossip::ALPN {
                            if let Err(e) = state.gossip.handle_connection(conn).await {
                                tracing::debug!(%remote, "gossip connection ended with error: {e:#}");
                            }
                        } else if let Err(e) =
                            crate::net::sync::serve(conn, state, &mut permit).await
                        {
                            tracing::warn!(%remote, "sync connection ended with error: {e:#}");
                        }
                        drop(permit);
                    }
                    Err(e) => tracing::warn!("incoming connection failed: {e}"),
                }
            });
        }
        tracing::info!("iroh accept loop stopped (endpoint closed)");
    });
}

// ---------------------------------------------------------------------------------------------
// How long a door may hold its seat (security pass, 2026-10-21)

/// The whole of a one-question door's conversation - delivery, fragments: an ask, an answer, a
/// goodbye. Generous for a slow relay; what it bounds is a peer that stops reading.
pub const ONE_SHOT_WALL: std::time::Duration = std::time::Duration::from_secs(60);

/// How long a door, its answer sent, waits for the asker to hang up - sync's own (`serve_on`).
pub const LINGER: std::time::Duration = std::time::Duration::from_secs(5);

/// A file connection that carries no stream data this long is closed. Pings don't count: our
/// keep-alive sends them, and they kept a parked connection's seat forever.
const BLOB_IDLE: std::time::Duration = std::time::Duration::from_secs(30);

/// The serve side's first stream and first frame, within the first-frame deadline sync uses.
pub async fn first_ask<T>(
    state: &crate::AppState,
    ask: impl std::future::Future<Output = Result<T>>,
) -> Result<T> {
    let deadline = state.admission.limits().first_frame;
    tokio::time::timeout(deadline, ask)
        .await
        .map_err(|_| anyhow!("no first frame within {}ms", deadline.as_millis()))?
}

/// The answer is sent: give the asker `LINGER` to read it and hang up, then go - dropping the
/// connection closes it.
pub async fn linger(conn: &Connection) {
    let _ = tokio::time::timeout(LINGER, conn.closed()).await;
}

/// Return once `conn` has moved no stream data for `idle`, closing it.
async fn close_when_idle(conn: &Connection, idle: std::time::Duration) {
    let moved = |c: &Connection| {
        let s = c.stats();
        s.frame_rx.stream + s.frame_tx.stream
    };
    let mut last = moved(conn);
    loop {
        tokio::time::sleep(idle).await;
        let now = moved(conn);
        if now == last {
            conn.close(0u8.into(), b"idle");
            return;
        }
        last = now;
    }
}

// ---------------------------------------------------------------------------------------------
// Frame IO: 4-byte big-endian length prefix + canonical CBOR message body.

pub async fn write_frame(send: &mut SendStream, msg: &SyncMessage) -> Result<()> {
    let body = msg.encode().map_err(|e| anyhow!("encoding sync frame: {e}"))?;
    let len = u32::try_from(body.len()).map_err(|_| anyhow!("frame too large"))?;
    send.write_all(&len.to_be_bytes()).await.context("writing frame length")?;
    send.write_all(&body).await.context("writing frame body")?;
    Ok(())
}

/// Read one frame; `Ok(None)` on a clean end-of-stream at a frame boundary.
pub async fn read_frame(recv: &mut RecvStream) -> Result<Option<SyncMessage>> {
    let mut len_bytes = [0u8; 4];
    match recv.read_exact(&mut len_bytes).await {
        Ok(()) => {}
        // The peer finishing the stream before/at a length prefix is the normal end.
        Err(_) => return Ok(None),
    }
    let len = u32::from_be_bytes(len_bytes) as usize;
    if len > MAX_SYNC_FRAME_BYTES {
        return Err(anyhow!("sync frame of {len} bytes exceeds limit"));
    }
    let mut body = vec![0u8; len];
    recv.read_exact(&mut body).await.context("reading frame body")?;
    let msg = SyncMessage::decode(&body).map_err(|e| anyhow!("undecodable sync frame: {e}"))?;
    Ok(Some(msg))
}

#[cfg(test)]
mod port_tests {
    use super::*;

    fn scratch(tag: &str) -> std::path::PathBuf {
        static UNIQUE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = UNIQUE.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let dir = std::env::temp_dir()
            .join(format!("ringtome-p2p-port-{tag}-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// A free UDP port, as the OS hands one out - released before the endpoint claims it.
    fn free_udp_port() -> u16 {
        std::net::UdpSocket::bind("0.0.0.0:0").unwrap().local_addr().unwrap().port()
    }

    /// `RINGTOME_P2P_PORT` (2026-09-25): an endpoint told a port listens on it - which is what
    /// lets a container publish it - and a second node asking for the same port fails its boot
    /// rather than quietly listening somewhere nobody forwarded.
    #[tokio::test]
    async fn a_fixed_p2p_port_is_the_port_bound_and_a_taken_one_refuses() {
        std::env::remove_var("RINGTOME_ENVELOPE_KEY");
        let port = free_udp_port();
        let dir = scratch("a");
        let ks = Keystore::load(&dir).unwrap();
        let ep = build_endpoint(&ks, &crate::net::discovery::DiscoveryMode::Off, Some(port))
            .await
            .unwrap();
        let bound: Vec<u16> = ep.bound_sockets().iter().map(|s| s.port()).collect();
        assert!(bound.contains(&port), "bound {bound:?}, asked for {port}");

        let dir_b = scratch("b");
        let ks_b = Keystore::load(&dir_b).unwrap();
        let second =
            build_endpoint(&ks_b, &crate::net::discovery::DiscoveryMode::Off, Some(port)).await;
        assert!(second.is_err(), "a taken port fails the boot");

        // And unset keeps iroh's own choice: some port, not ours.
        let dir_c = scratch("c");
        let ks_c = Keystore::load(&dir_c).unwrap();
        let free =
            build_endpoint(&ks_c, &crate::net::discovery::DiscoveryMode::Off, None).await.unwrap();
        assert!(free.bound_sockets().iter().all(|s| s.port() != port));

        ep.close().await;
        free.close().await;
        for d in [dir, dir_b, dir_c] {
            let _ = std::fs::remove_dir_all(d);
        }
    }

    /// Two endpoints on loopback; `b` connected to `a` on the blob protocol.
    async fn a_pair(
        tag: &str,
    ) -> (Endpoint, Endpoint, Connection, Connection, Vec<std::path::PathBuf>) {
        std::env::remove_var("RINGTOME_ENVELOPE_KEY");
        let dirs = vec![scratch(&format!("{tag}-a")), scratch(&format!("{tag}-b"))];
        let off = crate::net::discovery::DiscoveryMode::Off;
        let a = build_endpoint(&Keystore::load(&dirs[0]).unwrap(), &off, None).await.unwrap();
        let b = build_endpoint(&Keystore::load(&dirs[1]).unwrap(), &off, None).await.unwrap();
        let addr = crate::net::sync::endpoint_addr(&a.id().to_string(), &addr_strings(&a)).unwrap();
        let accepting = {
            let a = a.clone();
            tokio::spawn(async move { a.accept().await.unwrap().await.unwrap() })
        };
        let at_b = dial(&Unplugged::default(), &b, addr, crate::files::BLOB_ALPN).await.unwrap();
        let at_a = accepting.await.unwrap();
        (a, b, at_a, at_b, dirs)
    }

    /// The 2026-10-21 seat-holder: a file connection that says nothing was served until it
    /// closed, and our keep-alive kept it from ever going idle. Now it is closed - and one that
    /// keeps moving data is not.
    #[tokio::test]
    async fn a_parked_file_connection_loses_its_seat_and_a_busy_one_keeps_it() {
        let idle = std::time::Duration::from_millis(600);
        let (a, b, at_a, at_b, dirs) = a_pair("idle").await;
        let started = std::time::Instant::now();
        tokio::time::timeout(std::time::Duration::from_secs(10), close_when_idle(&at_a, idle))
            .await
            .expect("a parked connection is closed within a few idle windows");
        assert!(started.elapsed() >= idle, "not before one window has passed");
        tokio::time::timeout(std::time::Duration::from_secs(5), at_b.closed())
            .await
            .expect("the parked side hears the close");
        a.close().await;
        b.close().await;

        let (a, b, at_a, at_b, more) = a_pair("busy").await;
        let talking = tokio::spawn(async move {
            loop {
                let mut s = at_b.open_uni().await.unwrap();
                s.write_all(b"still here").await.unwrap();
                s.finish().unwrap();
                tokio::time::sleep(std::time::Duration::from_millis(150)).await;
            }
        });
        let reading = {
            let at_a = at_a.clone();
            tokio::spawn(async move {
                while let Ok(mut s) = at_a.accept_uni().await {
                    let _ = s.read_to_end(64).await;
                }
            })
        };
        let watched = tokio::time::timeout(idle * 5, close_when_idle(&at_a, idle)).await;
        assert!(watched.is_err(), "a connection moving data outlasts five idle windows");
        talking.abort();
        reading.abort();
        a.close().await;
        b.close().await;
        for d in dirs.into_iter().chain(more) {
            let _ = std::fs::remove_dir_all(d);
        }
    }
}

#[cfg(test)]
mod dark_tests {
    use super::*;

    /// A computer that doesn't answer is left a minute, then two, four... never past ten.
    #[test]
    fn a_dark_computer_waits_longer_each_time_it_stays_dark() {
        let m = std::time::Duration::from_secs(60);
        let spans: Vec<u64> = (1..=6).map(|s| dark_span(m, s).as_secs()).collect();
        assert_eq!(spans, vec![60, 120, 240, 480, 600, 600]);
        assert_eq!(dark_span(m, u32::MAX).as_secs(), 600, "no overflow however long");
    }
}
