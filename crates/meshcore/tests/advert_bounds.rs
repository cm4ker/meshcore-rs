use meshcore::advert::{ADV_TYPE_REPEATER, AdvertData};
use meshcore::identity::{Identity, LocalIdentity};
use meshcore::mesh::{Mesh, MeshApp, MeshCtx};
use meshcore::packet::*;
use meshcore::prefs::NodePrefs;
use meshcore::radio::RadioParams;
use meshcore::repeater::{BoardInfo, Repeater};
use meshcore::{MAX_ADVERT_DATA_SIZE, MAX_PACKET_PAYLOAD, MAX_TRANS_UNIT};

fn context(seed: u8) -> MeshCtx {
    MeshCtx::new(LocalIdentity::from_seed(&[seed; 32]), [seed; 16], RadioParams::default(), 1_760_000_000)
}

fn wire(pkt: &Packet) -> Vec<u8> {
    let mut raw = [0; MAX_TRANS_UNIT];
    let len = pkt.write_to(&mut raw).unwrap();
    raw[..len].to_vec()
}

fn full_advert() -> Packet {
    let mut sender = context(2);
    let mut data = [0; MAX_ADVERT_DATA_SIZE];
    let len = AdvertData::new(ADV_TYPE_REPEATER, "A repeater with a full-length name").encode(&mut data);
    assert_eq!(len, MAX_ADVERT_DATA_SIZE);
    let mut pkt = *sender.create_advert(&data).unwrap();
    pkt.set_route_type(ROUTE_TYPE_FLOOD);
    pkt
}

#[test]
fn unsigned_advert_suffixes_cannot_bypass_flood_deduplication() {
    let mut relay = Mesh::new(context(1), Repeater::new(NodePrefs::default(), BoardInfo::default()));
    relay.begin(0);
    let original = full_advert();
    let mut hashes = Vec::new();
    for (suffix, length) in [(0x11, 1), (0x22, 1), (0x33, MAX_PACKET_PAYLOAD - original.payload_len)] {
        let mut modified = original.clone();
        modified.payload[original.payload_len..original.payload_len + length].fill(suffix);
        modified.payload_len += length;
        hashes.push(modified.calculate_hash());
        relay.on_rx_frame(10, &wire(&modified), 10.0, -70.0);
    }
    assert_ne!(hashes[0], hashes[1], "the unsigned bytes change the duplicate key");
    assert_eq!(relay.ctx.outbound_len(), 0, "an advert must authenticate its entire payload");

    relay.on_rx_frame(20, &wire(&original), 10.0, -70.0);
    relay.on_rx_frame(30, &wire(&original), 10.0, -70.0);
    let forwarded: Vec<_> = relay.ctx.outbound().collect();
    assert_eq!(forwarded.len(), 1, "the intact advert is forwarded once");
    assert_eq!(forwarded[0].payload(), original.payload());
    assert_eq!(forwarded[0].path_hash_count(), 1);
}

#[derive(Default)]
struct Receiver {
    adverts: Vec<Vec<u8>>,
}

impl MeshApp for Receiver {
    fn on_advert_recv(&mut self, _: &mut MeshCtx, _: &Packet, _: &Identity, _: u32, data: &[u8]) {
        self.adverts.push(data.to_vec());
    }
}

#[test]
fn overlong_adverts_are_not_delivered_as_verified_adverts() {
    for route in [ROUTE_TYPE_FLOOD, ROUTE_TYPE_TRANSPORT_FLOOD, ROUTE_TYPE_DIRECT, ROUTE_TYPE_TRANSPORT_DIRECT] {
        let mut receiver = Mesh::new(context(1), Receiver::default());
        receiver.begin(0);
        let mut pkt = full_advert();
        pkt.set_route_type(route);
        pkt.payload[pkt.payload_len] = 0xA5;
        pkt.payload_len += 1;
        receiver.on_rx_frame(10, &wire(&pkt), 10.0, -70.0);
        assert!(receiver.app.adverts.is_empty(), "route {route}: unsigned suffix accepted");
    }
}

#[test]
fn supported_advert_lengths_still_verify_all_app_data() {
    let mut sender = context(2);
    let mut receiver = Mesh::new(context(1), Receiver::default());
    receiver.begin(0);
    for len in 0..=MAX_ADVERT_DATA_SIZE {
        let data = vec![0x42; len];
        let mut pkt = sender.create_advert(&data).unwrap();
        pkt.set_route_type(ROUTE_TYPE_DIRECT);
        receiver.on_rx_frame(10, &wire(&pkt), 10.0, -70.0);
        assert_eq!(receiver.app.adverts.last(), Some(&data));
        if len != 0 {
            pkt.payload[pkt.payload_len - 1] ^= 1;
            receiver.on_rx_frame(20, &wire(&pkt), 10.0, -70.0);
        }
        assert_eq!(receiver.app.adverts.len(), len + 1, "tampered signed bytes must be rejected");
    }
}
