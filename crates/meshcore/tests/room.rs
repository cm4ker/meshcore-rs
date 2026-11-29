//! Room server behaviour against simulated clients, exchanging real wire frames.

use meshcore::advert::{ADV_TYPE_ROOM, AdvertData};
use meshcore::crypto::{self, Secret};
use meshcore::identity::{Identity, LocalIdentity};
use meshcore::mesh::{Mesh, MeshApp, MeshCtx};
use meshcore::packet::*;
use meshcore::prefs::NodePrefs;
use meshcore::radio::RadioParams;
use meshcore::repeater::{BoardInfo, Repeater};

const T0: u32 = 1_760_000_000;
const LATER: u64 = 60_000;

fn room_server(prefs: NodePrefs) -> Mesh<Repeater> {
    let id = LocalIdentity::from_seed(&[1; 32]);
    let ctx = MeshCtx::new(id, [1; 16], RadioParams::default(), T0);
    let board = BoardInfo { manufacturer: "Test".into(), batt_mv: 4100, ..Default::default() };
    let mut m = Mesh::new(ctx, Repeater::new_room_server(prefs, board));
    m.begin(0);
    m
}

fn drain_tx<A: MeshApp>(m: &mut Mesh<A>, now: u64) -> Vec<Vec<u8>> {
    m.poll(now);
    let mut out = Vec::new();
    while m.tx_pending(now) {
        let f = m.tx_take(now).unwrap();
        out.push(f.bytes().to_vec());
        m.tx_done(now);
    }
    out
}

fn frame(pkt: &Packet) -> Vec<u8> {
    let mut buf = [0u8; 255];
    let n = pkt.write_to(&mut buf).unwrap();
    buf[..n].to_vec()
}

/// A room client: knows the server, records what it receives.
#[derive(Default)]
struct Client {
    peer: Option<(Identity, Secret)>,
    responses: Vec<Vec<u8>>,
    texts: Vec<Vec<u8>>,
    acks: Vec<Vec<u8>>,
}

impl MeshApp for Client {
    fn search_peers_by_hash(&mut self, _ctx: &mut MeshCtx, hash: u8) -> usize {
        self.peer.map(|(id, _)| id.is_hash_match_v1(hash) as usize).unwrap_or(0)
    }
    fn peer_shared_secret(&mut self, _ctx: &mut MeshCtx, _idx: usize) -> Option<Secret> {
        self.peer.map(|(_, s)| s)
    }
    fn on_peer_data_recv(&mut self, _: &mut MeshCtx, _: &Packet, t: u8, _: usize, _: &Secret, data: &[u8]) {
        match t {
            PAYLOAD_TYPE_RESPONSE => self.responses.push(data.to_vec()),
            PAYLOAD_TYPE_TXT_MSG => self.texts.push(data.to_vec()),
            _ => {}
        }
    }
    fn on_peer_path_recv(
        &mut self, _: &mut MeshCtx, _: &Packet, _: usize, _: &Secret, _: u8, _: &[u8], extra_type: u8, extra: &[u8],
    ) -> bool {
        if extra_type == PAYLOAD_TYPE_RESPONSE {
            self.responses.push(extra.to_vec());
        }
        false
    }
    fn on_ack_recv(&mut self, _: &mut MeshCtx, pkt: &Packet, _: u32) -> bool {
        self.acks.push(pkt.payload().to_vec());
        false
    }
}

struct Member {
    m: Mesh<Client>,
    room: Identity,
    secret: Secret,
    ts: u32,
}

impl Member {
    fn new(seed: u8, room: Identity) -> Self {
        let id = LocalIdentity::from_seed(&[seed; 32]);
        let secret = id.calc_shared_secret(&room.pub_key).unwrap();
        let ctx = MeshCtx::new(id, [seed; 16], RadioParams::default(), T0);
        let mut m = Mesh::new(ctx, Client::default());
        m.app.peer = Some((room, secret));
        m.begin(0);
        Self { m, room, secret, ts: T0 + 100 }
    }

    fn pub_key(&self) -> [u8; 32] {
        *self.m.ctx.self_id.pub_key()
    }

    fn next_ts(&mut self) -> u32 {
        self.ts += 10;
        self.ts
    }

    /// Flood ANON_REQ login: `[timestamp][sync_since][password]`.
    fn login(&mut self, sync_since: u32, password: &str) -> Packet {
        let mut data = self.next_ts().to_le_bytes().to_vec();
        data.extend_from_slice(&sync_since.to_le_bytes());
        data.extend_from_slice(password.as_bytes());
        let mut req = self.m.ctx.create_anon_datagram(&self.room, &self.secret, &data).unwrap();
        req.set_route_type(ROUTE_TYPE_FLOOD);
        req.set_path_hash_size_and_count(1, 0);
        *req
    }

    fn zero_hop(&mut self, payload_type: u8, data: &[u8]) -> Packet {
        let mut p = self.m.ctx.create_datagram(payload_type, &self.room, &self.secret, data).unwrap();
        p.set_route_type(ROUTE_TYPE_DIRECT);
        p.path_len = 0;
        *p
    }

    /// TXT_MSG with `flags` (0 = plain post, 3 = CLI command); returns the packet and its data.
    fn text(&mut self, flags: u8, text: &str) -> (Packet, Vec<u8>) {
        let mut data = self.next_ts().to_le_bytes().to_vec();
        data.push(flags << 2);
        data.extend_from_slice(text.as_bytes());
        (self.zero_hop(PAYLOAD_TYPE_TXT_MSG, &data), data)
    }

    fn request(&mut self, body: &[u8]) -> Packet {
        let mut data = self.next_ts().to_le_bytes().to_vec();
        data.extend_from_slice(body);
        self.zero_hop(PAYLOAD_TYPE_REQ, &data)
    }

    /// Tell the server the (zero-hop) path back to us, so it can answer DIRECT.
    fn send_path(&mut self) -> Packet {
        let mut p = self.m.ctx.create_path_return(self.room.hash(), &self.secret, 0, &[], 0, &[]).unwrap();
        p.set_route_type(ROUTE_TYPE_DIRECT);
        p.path_len = 0;
        *p
    }
}

fn ack_of(parts: &[&[u8]]) -> [u8; 4] {
    let mut ack = [0u8; 4];
    crypto::sha256(&mut ack, parts);
    ack
}

fn ack_packet(ack: &[u8]) -> Packet {
    let mut p = Packet::with_type(PAYLOAD_TYPE_ACK);
    p.set_payload(ack);
    p.set_route_type(ROUTE_TYPE_DIRECT);
    p.path_len = 0;
    p
}

fn text_of(data: &[u8], from: usize) -> &[u8] {
    let end = data[from..].iter().position(|&b| b == 0).map_or(data.len(), |p| p + from);
    &data[from..end]
}

/// Deliver every frame in `tx` to `who`.
fn deliver(who: &mut Member, tx: &[Vec<u8>], now: u64) {
    for f in tx {
        who.m.on_rx_frame(now, f, 7.0, -60.0);
    }
}

#[test]
fn room_acl_pages_apply_admin_filter_and_require_admin() {
    use meshcore::mcrs::{OPCODE, SUB_ACL_PAGE};
    use meshcore::repeater::{PERM_ACL_ADMIN, PERM_ACL_GUEST, PERM_ACL_READ_WRITE};

    let mut r = room_server(NodePrefs::room_server_defaults());
    let room_id = r.ctx.self_id.id;
    let mut admin = Member::new(2, room_id);
    let mut member = Member::new(3, room_id);
    let other = LocalIdentity::from_seed(&[5; 32]);

    let mut saved_acl = Vec::new();
    for (seed, permissions) in [(2, PERM_ACL_ADMIN), (3, PERM_ACL_READ_WRITE), (4, PERM_ACL_GUEST), (5, PERM_ACL_ADMIN)] {
        let identity = LocalIdentity::from_seed(&[seed; 32]);
        let mut record = [0; 136];
        record[..32].copy_from_slice(identity.pub_key());
        record[32] = permissions;
        saved_acl.extend_from_slice(&record);
    }
    r.app.acl_load(&saved_acl, &r.ctx.self_id);

    let mut now = 10;
    for body in [[0x05, 0, 0], [OPCODE, SUB_ACL_PAGE, 0]] {
        let req = member.request(&body);
        r.on_rx_frame(now, &frame(&req), 7.0, -60.0);
        now += LATER;
        assert!(drain_tx(&mut r, now).is_empty());
    }

    let req = admin.request(&[OPCODE, SUB_ACL_PAGE, 1]);
    r.on_rx_frame(now, &frame(&req), 7.0, -60.0);
    now += LATER;
    let tx = drain_tx(&mut r, now);
    assert_eq!(tx.len(), 1);
    deliver(&mut admin, &tx, now);
    let reply = admin.m.app.responses.pop().expect("admin ACL page");
    assert_eq!(&reply[..4], &admin.ts.to_le_bytes());
    assert_eq!(&reply[4..7], &[SUB_ACL_PAGE, 2, 1]);
    assert_eq!(&reply[7..13], &other.pub_key()[..6]);
    assert_eq!(reply[13], PERM_ACL_ADMIN);
}

#[test]
fn room_advert_and_role() {
    let mut r = room_server(NodePrefs::room_server_defaults());
    r.app.start(&mut r.ctx);
    let tx = drain_tx(&mut r, 17_000);
    let pkt = Packet::parse(&tx[0]).unwrap();
    let adv = AdvertData::parse(&pkt.payload()[100..]).unwrap();
    assert_eq!(adv.adv_type, ADV_TYPE_ROOM);
    assert_eq!(adv.name.as_deref(), Some("Rust Room"));
    assert_eq!(r.app.handle_command(&mut r.ctx, 0, "get role"), "> room_server");
    assert_eq!(r.app.handle_command(&mut r.ctx, 0, "get repeat"), "> off");
    assert_eq!(r.app.handle_command(&mut r.ctx, 0, "set repeat on"), "ERR - repeat now deprecated");
    assert_eq!(r.app.handle_command(&mut r.ctx, 0, "neighbors"), "not supported");
}

#[test]
fn posts_are_pushed_to_other_members_until_acked() {
    let mut r = room_server(NodePrefs::room_server_defaults());
    let room_id = r.ctx.self_id.id;
    let mut a = Member::new(2, room_id);
    let mut b = Member::new(3, room_id);

    // public room (no room password): both log in read-write
    let mut now = 1000;
    for who in [&mut a, &mut b] {
        let req = who.login(0, "");
        r.on_rx_frame(now, &frame(&req), 7.0, -60.0);
        now += LATER;
        let tx = drain_tx(&mut r, now);
        assert_eq!(tx.len(), 1, "login reply only");
        deliver(who, &tx, now);
        let resp = who.m.app.responses.pop().expect("login response");
        assert_eq!(resp[4], 0, "RESP_SERVER_LOGIN_OK");
        assert_eq!(resp[6], 0, "not admin");
        assert_eq!(resp[7], 2, "PERM_ACL_READ_WRITE");
        assert_eq!(resp[12], 1, "room firmware level");
    }
    assert_eq!(r.app.clients().len(), 2);

    // A posts; the server ACKs (flood: no path to A yet)
    let (post, data) = a.text(0, "hello room");
    r.on_rx_frame(now, &frame(&post), 7.0, -60.0);
    let tx = drain_tx(&mut r, now + 1000);
    assert_eq!(tx.len(), 1);
    let ack = Packet::parse(&tx[0]).unwrap();
    assert_eq!(ack.payload_type(), PAYLOAD_TYPE_ACK);
    assert_eq!(ack.payload(), ack_of(&[&data, &a.pub_key()]));
    assert_eq!(r.app.room_stats(), Some((1, 0)));

    // a retry (same timestamp) is ACKed again but not stored twice
    r.on_rx_frame(now + 2000, &frame(&post), 7.0, -60.0);
    assert_eq!(r.app.room_stats(), Some((1, 0)));

    // after POST_SYNC_DELAY the post is pushed to B only (never back to its author)
    now += LATER;
    let mut pushed = Vec::new();
    for k in 0..5 {
        pushed.extend(drain_tx(&mut r, now + k * 1000));
    }
    let pushes: Vec<_> = pushed.iter().map(|f| Packet::parse(f).unwrap()).filter(|p| p.payload_type() == PAYLOAD_TYPE_TXT_MSG).collect();
    assert_eq!(pushes.len(), 1, "one push, to B");
    assert_eq!(pushes[0].payload()[0], b.m.ctx.self_id.id.hash());
    deliver(&mut b, &pushed, now + 5000);
    let got = b.m.app.texts.pop().expect("B got the post");
    assert_eq!(got[4] >> 2, 2, "TXT_TYPE_SIGNED_PLAIN");
    assert_eq!(&got[5..9], &a.pub_key()[..4], "author prefix");
    assert_eq!(text_of(&got, 9), b"hello room");
    let post_ts = u32::from_le_bytes(got[..4].try_into().unwrap());

    // B acknowledges: its sync_since moves to the post, nothing more is pushed
    let ack = ack_of(&[&got[..9 + 10], &b.pub_key()]);
    r.on_rx_frame(now + 6000, &frame(&ack_packet(&ack)), 7.0, -60.0);
    let bi = r.app.clients().iter().position(|c| c.id == b.m.ctx.self_id.id).unwrap();
    assert_eq!(r.app.clients()[bi].room.sync_since, post_ts);
    assert_eq!(r.app.clients()[bi].room.pending_ack, 0);
    now += 2 * LATER;
    for k in 0..20 {
        assert!(drain_tx(&mut r, now + k * 1000).is_empty(), "nothing left to push");
    }

    // a system post (serial `room.post`) goes to both members
    assert_eq!(r.app.handle_command(&mut r.ctx, 0, "room.post maintenance at 5"), "OK");
    now += LATER;
    let mut pushed = Vec::new();
    for k in 0..40 {
        pushed.extend(drain_tx(&mut r, now + k * 1000));
    }
    let dests: Vec<u8> = pushed.iter().map(|f| Packet::parse(f).unwrap()).filter(|p| p.payload_type() == PAYLOAD_TYPE_TXT_MSG).map(|p| p.payload()[0]).collect();
    assert!(dests.contains(&a.m.ctx.self_id.id.hash()) && dests.contains(&b.m.ctx.self_id.id.hash()), "{dests:?}");
    assert_eq!(r.app.room_stats().unwrap().0, 2);
}

#[test]
fn unacked_push_gives_up_after_three_attempts() {
    let mut r = room_server(NodePrefs::room_server_defaults());
    let room_id = r.ctx.self_id.id;
    let mut a = Member::new(2, room_id);
    let mut b = Member::new(3, room_id);
    for who in [&mut a, &mut b] {
        let req = who.login(0, "");
        r.on_rx_frame(1000, &frame(&req), 7.0, -60.0);
    }
    drain_tx(&mut r, LATER);
    let (post, _) = a.text(0, "anyone?");
    r.on_rx_frame(LATER, &frame(&post), 7.0, -60.0);
    let mut pushes = 0;
    for k in 0..300u64 {
        pushes += drain_tx(&mut r, 2 * LATER + k * 1000)
            .iter()
            .filter(|f| Packet::parse(f).unwrap().payload_type() == PAYLOAD_TYPE_TXT_MSG)
            .count();
    }
    assert_eq!(pushes, 3, "B never ACKs: 3 attempts (12 s flood timeout each), then evicted");
}

#[test]
fn keep_alive_reports_unsynced_count() {
    let mut r = room_server(NodePrefs::room_server_defaults());
    let room_id = r.ctx.self_id.id;
    let mut a = Member::new(2, room_id);
    let mut b = Member::new(3, room_id);
    for who in [&mut a, &mut b] {
        let req = who.login(0, "");
        r.on_rx_frame(1000, &frame(&req), 7.0, -60.0);
    }
    drain_tx(&mut r, LATER);
    for text in ["one", "two"] {
        let (post, _) = a.text(0, text);
        r.on_rx_frame(LATER, &frame(&post), 7.0, -60.0);
    }
    assert_eq!(drain_tx(&mut r, LATER + 500).len(), 2, "the posts' ACKs");

    // B tells the server its path, then sends a direct keep-alive (REQ type 2)
    let path = b.send_path();
    r.on_rx_frame(LATER + 200, &frame(&path), 7.0, -60.0);
    let ka = b.request(&[0x02]);
    let ka_data = {
        let mut d = b.ts.to_le_bytes().to_vec();
        d.extend_from_slice(&[0x02, 0, 0, 0, 0]);
        d
    };
    r.on_rx_frame(LATER + 300, &frame(&ka), 7.0, -60.0);
    let tx = drain_tx(&mut r, LATER + 1000);
    assert_eq!(tx.len(), 1);
    let ack = Packet::parse(&tx[0]).unwrap();
    assert_eq!(ack.payload_type(), PAYLOAD_TYPE_ACK);
    assert!(ack.is_route_direct());
    assert_eq!(&ack.payload()[..4], &ack_of(&[&ka_data, &b.pub_key()]));
    assert_eq!(ack.payload()[4], 2, "two posts B has not seen");
}

#[test]
fn room_password_admin_cli_and_status() {
    let prefs = NodePrefs { guest_password: "club".into(), ..NodePrefs::room_server_defaults() };
    let mut r = room_server(prefs);
    let room_id = r.ctx.self_id.id;

    // wrong room password: silence
    let mut x = Member::new(4, room_id);
    let req = x.login(0, "nope");
    r.on_rx_frame(1000, &frame(&req), 7.0, -60.0);
    assert!(drain_tx(&mut r, LATER).is_empty());
    assert!(r.app.clients().is_empty());

    // the right one: read-write; the admin password: admin
    let mut m = Member::new(2, room_id);
    let req = m.login(0, "club");
    r.on_rx_frame(LATER, &frame(&req), 7.0, -60.0);
    let mut admin = Member::new(3, room_id);
    let req = admin.login(0, "password");
    r.on_rx_frame(LATER + 10, &frame(&req), 7.0, -60.0);
    let tx = drain_tx(&mut r, 2 * LATER);
    deliver(&mut admin, &tx, 2 * LATER);
    let resp = admin.m.app.responses.pop().unwrap();
    assert_eq!((resp[6], resp[7]), (1, 3), "admin");

    // only admins can run CLI commands; a member's command gets no reply and no ACK
    let (cmd, _) = m.text(3, "get name");
    r.on_rx_frame(3 * LATER, &frame(&cmd), 7.0, -60.0);
    assert!(drain_tx(&mut r, 4 * LATER).is_empty());
    let (cmd, _) = admin.text(3, "get name");
    r.on_rx_frame(4 * LATER, &frame(&cmd), 7.0, -60.0);
    let tx = drain_tx(&mut r, 5 * LATER);
    deliver(&mut admin, &tx, 5 * LATER);
    let reply = admin.m.app.texts.pop().unwrap();
    assert_eq!(reply[4], 1 << 2, "TXT_TYPE_CLI_DATA");
    assert_eq!(text_of(&reply, 5), b"> Rust Room");

    // status: the repeater block with the room counters at the end
    let (post, _) = m.text(0, "hi");
    r.on_rx_frame(5 * LATER, &frame(&post), 7.0, -60.0);
    drain_tx(&mut r, 5 * LATER + 1000);
    let q = admin.request(&[0x01, 0, 0, 0, 0]);
    r.on_rx_frame(6 * LATER, &frame(&q), 7.0, -60.0);
    let tx = drain_tx(&mut r, 7 * LATER);
    deliver(&mut admin, &tx, 7 * LATER);
    let st = admin.m.app.responses.pop().unwrap();
    assert_eq!(u16::from_le_bytes(st[4..6].try_into().unwrap()), 4100, "battery mV");
    assert_eq!(u16::from_le_bytes(st[4 + 48..4 + 50].try_into().unwrap()), 1, "n_posted");

    // only admins are persisted, with their sync_since
    let acl = r.app.acl_serialize();
    assert_eq!(acl.len(), 136 + 2 + 4, "a record, then the timestamps");
    assert_eq!(&acl[..32], &admin.pub_key());
    let mut again = room_server(NodePrefs::room_server_defaults());
    let self_id = again.ctx.self_id.clone();
    again.app.acl_load(&acl, &self_id);
    assert!(again.app.clients()[0].is_admin());
    let stamp = |m: &Mesh<Repeater>| m.app.clients().iter().find(|c| c.is_admin()).unwrap().last_timestamp;
    assert_eq!(stamp(&again), stamp(&r));
}

/// The firmware's hosted room (`set room on`): repeater and room share one radio, so every
/// frame reaches both and neither hears the other's transmissions.
#[test]
fn room_hosted_beside_a_repeater() {
    let mut rep = {
        let id = LocalIdentity::from_seed(&[9; 32]);
        let ctx = MeshCtx::new(id, [9; 16], RadioParams::default(), T0);
        let mut m = Mesh::new(ctx, Repeater::new(NodePrefs::default(), BoardInfo::default()));
        m.begin(0);
        m
    };
    let mut r = room_server(NodePrefs::room_server_defaults());
    rep.share_tx_budget_with_room(&mut r);
    assert_ne!(rep.ctx.self_id.id.hash(), r.ctx.self_id.id.hash());
    let mut a = Member::new(2, r.ctx.self_id.id);

    // a login flood that came one hop: the room answers, the repeater re-floods it as usual
    let mut req = a.login(0, "");
    req.set_path_hash_size_and_count(1, 1);
    req.path[0] = 0x42;
    rep.on_rx_frame(1000, &frame(&req), 7.0, -60.0);
    r.on_rx_frame(1000, &frame(&req), 7.0, -60.0);
    let room_tx = drain_tx(&mut r, LATER);
    assert_eq!(room_tx.len(), 1);
    assert_eq!(Packet::parse(&room_tx[0]).unwrap().payload_type(), PAYLOAD_TYPE_PATH);
    let rep_tx = drain_tx(&mut rep, LATER);
    assert_eq!(rep_tx.len(), 1);
    assert_eq!(Packet::parse(&rep_tx[0]).unwrap().path(), &[0x42, rep.ctx.self_id.id.hash()]);

    // a direct post on its last hop is the room's alone
    let (post, _) = a.text(0, "hi");
    rep.on_rx_frame(LATER, &frame(&post), 7.0, -60.0);
    r.on_rx_frame(LATER, &frame(&post), 7.0, -60.0);
    assert!(drain_tx(&mut rep, 2 * LATER).is_empty());
    let room_tx = drain_tx(&mut r, 2 * LATER);
    assert_eq!(Packet::parse(&room_tx[0]).unwrap().payload_type(), PAYLOAD_TYPE_ACK);
    assert_eq!(r.app.room_stats(), Some((1, 0)));
}

#[test]
fn hosted_room_and_repeater_share_credit_and_overdraft() {
    let radio = RadioParams { bw_khz: 7.8, sf: 12, cr: 8, ..RadioParams::default() };
    let id = LocalIdentity::from_seed(&[9; 32]);
    let ctx = MeshCtx::new(id, [9; 16], radio, T0);
    let prefs = NodePrefs { airtime_factor: 99.0, ..NodePrefs::default() };
    let mut rep = Mesh::new(ctx, Repeater::new(prefs, BoardInfo::default()));
    rep.begin(0);
    let mut room = room_server(NodePrefs::room_server_defaults());
    room.ctx.radio = radio;
    rep.share_tx_budget_with_room(&mut room);

    let credit = rep.ctx.remaining_tx_budget_ms();
    assert_eq!(credit, 36_000);
    room.begin(0);
    assert_eq!(room.ctx.remaining_tx_budget_ms(), credit);
    assert_eq!(room.app.handle_command(&mut room.ctx, 0, "get dutycycle"), "> 1.0%");
    assert_eq!(
        room.app.handle_command(&mut room.ctx, 0, "set dutycycle 100"),
        "ERROR: set the duty cycle on the host repeater",
    );

    let pkt = rep.ctx.create_raw_data(&[0xAA; meshcore::MAX_PACKET_PAYLOAD]).unwrap();
    rep.ctx.send_packet(pkt, 0, 0);
    let ack = room.ctx.create_ack(&[0; 4]);
    room.ctx.send_packet(ack, 0, 0);
    assert!(rep.tx_pending(0));
    let tx = rep.tx_take(0).unwrap();
    let airtime = radio.time_on_air_us(tx.len).div_ceil(1000);
    assert!(airtime > credit);
    assert!(!room.tx_pending(0));
    assert!(room.tx_take(0).is_none(), "the physical radio already has a frame");

    let timed_out_at = u64::from(tx.timeout_ms);
    rep.tx_failed(timed_out_at);
    assert!(!room.tx_pending(timed_out_at));
    assert!(room.tx_take(timed_out_at).is_none(), "the queued room packet must wait for shared credit");
    let next = room.next_deadline().unwrap();
    assert!(next > timed_out_at + u64::from(credit) * 100, "refill also pays the overdraft");

    let ready = next + 1000;
    assert!(room.tx_pending(ready));
    assert!(room.tx_take(ready).is_some());
    room.tx_done(ready + 5000);
    rep.poll(ready + 5000);
    assert_eq!(rep.ctx.remaining_tx_budget_ms(), credit - 5000);
    assert_eq!(rep.ctx.stats.n_packets_sent, 0);
    assert_eq!(room.ctx.stats.n_packets_sent, 1);

    assert_eq!(rep.app.handle_command(&mut rep.ctx, 0, "set dutycycle 5"), "OK - 5.0%");
    rep.poll(ready + 5000);
    assert_eq!(room.app.handle_command(&mut room.ctx, 0, "get dutycycle"), "> 5.0%");
}

#[test]
fn expired_floods_are_purged_while_the_shared_radio_or_budget_is_busy() {
    let radio = RadioParams { bw_khz: 7.8, sf: 12, cr: 8, ..RadioParams::default() };
    let id = LocalIdentity::from_seed(&[9; 32]);
    let ctx = MeshCtx::new(id, [9; 16], radio, T0);
    let prefs = NodePrefs { airtime_factor: 99.0, ..NodePrefs::default() };
    let mut rep = Mesh::new(ctx, Repeater::new(prefs, BoardInfo::default()));
    rep.begin(0);
    rep.app.set_flood_ttl_secs(5);
    let mut room = room_server(NodePrefs::room_server_defaults());
    room.ctx.radio = radio;
    rep.share_tx_budget_with_room(&mut room);
    let credit = rep.ctx.remaining_tx_budget_ms();

    let packet = room.ctx.create_raw_data(&[0xAA; meshcore::MAX_PACKET_PAYLOAD]).unwrap();
    room.ctx.send_packet(packet, 0, 0);
    let tx = room.tx_take(0).unwrap();
    let airtime = radio.time_on_air_us(tx.len).div_ceil(1000);
    assert!(airtime > credit);

    let mut flood = rep.ctx.create_raw_data(&[1]).unwrap();
    flood.set_route_type(ROUTE_TYPE_FLOOD);
    flood.set_path_hash_size_and_count(1, 1);
    rep.ctx.send_packet(flood, 0, 0);
    let direct = rep.ctx.create_ack(&[2; 4]);
    rep.ctx.send_packet(direct, 1, 0);

    assert!(!rep.tx_pending(5001));
    assert_eq!(rep.app.flood_expired(), 1);
    assert_eq!(rep.ctx.outbound_len(), 1, "the direct packet waits for the shared radio");
    assert_eq!(rep.ctx.remaining_tx_budget_ms(), credit);

    let failed_at = u64::from(tx.timeout_ms);
    assert!(failed_at > 5001);
    room.tx_failed(failed_at);
    assert!(!rep.tx_pending(failed_at));
    let mut flood = rep.ctx.create_raw_data(&[3]).unwrap();
    flood.set_route_type(ROUTE_TYPE_FLOOD);
    flood.set_path_hash_size_and_count(1, 1);
    rep.ctx.send_packet(flood, 0, 0);

    assert!(!rep.tx_pending(failed_at + 5001));
    assert_eq!(rep.app.flood_expired(), 2);
    assert_eq!(rep.ctx.outbound_len(), 1, "the direct packet waits for shared credit");
    assert_eq!(rep.ctx.remaining_tx_budget_ms(), 0);
    assert_eq!(rep.ctx.stats.total_air_time_ms, 0, "discarded floods use no airtime");
    assert_eq!(room.ctx.stats.total_air_time_ms, u64::from(airtime));
    assert_eq!(rep.ctx.stats.n_packets_sent, 0);
}

#[test]
fn flood_expiring_after_readiness_is_purged_before_tx_take() {
    for shared in [false, true] {
        let id = LocalIdentity::from_seed(&[9; 32]);
        let ctx = MeshCtx::new(id, [9; 16], RadioParams::default(), T0);
        let mut rep = Mesh::new(ctx, Repeater::new(NodePrefs::default(), BoardInfo::default()));
        rep.begin(0);
        rep.app.set_flood_ttl_secs(5);
        let mut room = room_server(NodePrefs::room_server_defaults());
        if shared {
            rep.share_tx_budget_with_room(&mut room);
        }
        let credit = rep.ctx.remaining_tx_budget_ms();

        let mut flood = rep.ctx.create_raw_data(&[1]).unwrap();
        flood.set_route_type(ROUTE_TYPE_FLOOD);
        flood.set_path_hash_size_and_count(1, 1);
        rep.ctx.send_packet(flood, 0, 0);
        let direct = rep.ctx.create_ack(&[2; 4]);
        rep.ctx.send_packet(direct, 1, 0);
        let mut own_flood = rep.ctx.create_raw_data(&[3]).unwrap();
        own_flood.set_route_type(ROUTE_TYPE_FLOOD);
        rep.ctx.send_packet(own_flood, 2, 0);

        assert!(rep.tx_pending(5000));
        assert_eq!(rep.ctx.outbound_len(), 3, "TTL includes the exact deadline");
        // The packet can expire while CAD is running after the readiness check.
        let tx = rep.tx_take(5001).unwrap();
        let sent = Packet::parse(tx.bytes()).unwrap();
        assert_eq!(sent.payload_type(), PAYLOAD_TYPE_ACK);
        assert_eq!(sent.payload(), &[2; 4]);
        assert_eq!(rep.app.flood_expired(), 1);
        assert_eq!(rep.ctx.outbound_len(), 1, "a locally originated flood is retained");
        assert_eq!(rep.ctx.remaining_tx_budget_ms(), credit);
        assert_eq!(rep.ctx.stats.total_air_time_ms, 0);
    }
}

#[test]
fn failed_tx_charges_the_selected_frame_airtime_once() {
    struct PerFrameCr;
    impl MeshApp for PerFrameCr {
        fn tx_coding_rate(&self, _: &MeshCtx, _: &Packet) -> Option<u8> {
            Some(8)
        }
    }

    let mut mesh = Mesh::new(room_server(NodePrefs::room_server_defaults()).ctx, PerFrameCr);
    mesh.begin(0);
    let pkt = mesh.ctx.create_raw_data(&[0x55; 84]).unwrap();
    mesh.ctx.send_packet(pkt, 0, 0);
    let credit = mesh.ctx.remaining_tx_budget_ms();
    let frame = mesh.tx_take(0).unwrap();
    assert_eq!(frame.cr, Some(8));
    let airtime = mesh.ctx.radio.with_cr(8).time_on_air_us(frame.len).div_ceil(1000);
    let now = u64::from(frame.timeout_ms);
    assert!(now > u64::from(airtime));
    mesh.tx_failed(now);
    mesh.tx_failed(now);
    mesh.tx_done(now);
    assert_eq!(mesh.ctx.remaining_tx_budget_ms(), credit - airtime);
    assert_eq!(mesh.ctx.stats.total_air_time_ms, u64::from(airtime));
    assert_eq!(mesh.ctx.stats.n_packets_sent, 0);
    assert_eq!(mesh.ctx.stats.n_sent_direct + mesh.ctx.stats.n_sent_flood, 0);
}
