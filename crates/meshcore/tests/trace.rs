use meshcore::companion::*;
use meshcore::identity::LocalIdentity;
use meshcore::mesh::{Mesh, MeshApp, MeshCtx};
use meshcore::packet::*;
use meshcore::radio::RadioParams;

fn context() -> MeshCtx {
    MeshCtx::new(LocalIdentity::from_seed(&[1; 32]), [1; 16], RadioParams::default(), 1_760_000_000)
}

fn command(flags: u8, path_bytes: usize) -> Vec<u8> {
    let mut frame = vec![CMD_SEND_TRACE_PATH];
    frame.extend_from_slice(&123u32.to_le_bytes());
    frame.extend_from_slice(&0u32.to_le_bytes());
    frame.push(flags);
    frame.resize(10 + path_bytes, 0x42);
    frame
}

#[test]
fn trace_command_rejects_unencodable_hop_counts_and_payload_overflow() {
    for (flags, path_bytes) in [(0, 64), (1, 128), (2, 176), (3, 176)] {
        let mut ctx = context();
        let mut node = Companion::new(CompanionPrefs::default(), Board::default());
        node.handle_frame(&mut ctx, &command(flags, path_bytes));
        assert_eq!(node.take_frame(), Some(vec![RESP_CODE_ERR, ERR_CODE_ILLEGAL_ARG]), "flags={flags}, bytes={path_bytes}");
        assert_eq!(ctx.outbound_len(), 0);
    }
}

#[test]
fn trace_command_preserves_the_largest_supported_paths() {
    for (flags, path_bytes) in [(0, 63), (1, 126), (2, 172), (3, 168)] {
        let mut ctx = context();
        let mut node = Companion::new(CompanionPrefs::default(), Board::default());
        node.handle_frame(&mut ctx, &command(flags, path_bytes));
        let packet = ctx.outbound().next().expect("trace queued");
        assert_eq!(packet.payload_len, 9 + path_bytes);
        assert_eq!(packet.path_len, 0);
        assert_eq!(&packet.payload[9..packet.payload_len], vec![0x42; path_bytes]);
        let mut wire = [0; 255];
        let len = packet.write_to(&mut wire).unwrap();
        assert_eq!(Packet::parse(&wire[..len]).unwrap().payload(), packet.payload());
    }
}

#[test]
fn direct_trace_builder_does_not_silently_truncate_paths() {
    for (flags, path_bytes) in [(0, 64), (1, 128), (2, 176), (3, 176)] {
        let mut ctx = context();
        let packet = ctx.create_trace(123, 0, flags);
        ctx.send_direct(packet, path_bytes as u8, &vec![0x42; path_bytes], 0);
        assert_eq!(ctx.outbound_len(), 0, "flags={flags}, bytes={path_bytes}");
    }
    let mut ctx = context();
    let packet = ctx.create_trace(123, 0, 0);
    ctx.send_direct(packet, 2, &[0x42], 0);
    assert_eq!(ctx.outbound_len(), 0, "a shorter buffer must not shorten the requested route");
}

#[derive(Default)]
struct Forwarder {
    received_snrs: Option<Vec<u8>>,
}

impl MeshApp for Forwarder {
    fn allow_packet_forward(&mut self, _: &MeshCtx, _: &Packet) -> bool {
        true
    }

    fn on_trace_recv(&mut self, _: &mut MeshCtx, _: &Packet, _: u32, _: u32, _: u8, snrs: &[u8], _: &[u8]) {
        self.received_snrs = Some(snrs.to_vec());
    }
}

#[test]
fn trace_forwarding_keeps_63_snrs_without_turning_the_64th_into_a_path_mode() {
    for (snrs, hops, forward) in [(62, 63, true), (63, 64, false), (63, 63, false)] {
        let mut node = Mesh::new(context(), Forwarder::default());
        node.begin(0);
        let mut packet = node.ctx.create_trace(123, 0, 0);
        packet.set_route_type(ROUTE_TYPE_DIRECT);
        packet.path_len = snrs;
        packet.path[..snrs as usize].fill(0x10);
        packet.payload[9..9 + hops].fill(node.ctx.self_id.id.hash());
        packet.payload_len = 9 + hops;
        let mut wire = [0; 255];
        let len = packet.write_to(&mut wire).unwrap();
        node.on_rx_frame(1, &wire[..len], 8.0, -70.0);
        node.poll(32_001);
        assert_eq!(node.ctx.outbound_len(), usize::from(forward), "snrs={snrs}, hops={hops}");
        if forward {
            let next = node.ctx.outbound().next().unwrap();
            assert_eq!(next.path_len, 63);
            let len = next.write_to(&mut wire).unwrap();
            let decoded = Packet::parse(&wire[..len]).unwrap();
            assert_eq!(decoded.path().len(), 63);
            assert_eq!(&decoded.path()[..62], &[0x10; 62]);
            assert_eq!(decoded.path()[62], 32);
        } else if snrs as usize == hops {
            assert_eq!(node.app.received_snrs, Some(vec![0x10; 63]));
        }
    }
}
