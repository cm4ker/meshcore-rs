use meshcore::companion::{CMD_APP_START, CMD_DEVICE_QUERY, CMD_SET_ADVERT_NAME};
use meshcore_fw_core::frames::FrameParser;

fn incoming(frame: &[u8]) -> Vec<u8> {
    let mut bytes = vec![b'<'];
    bytes.extend_from_slice(&(frame.len() as u16).to_le_bytes());
    bytes.extend_from_slice(frame);
    bytes
}

#[test]
fn a_new_usb_session_accepts_commands_after_an_incomplete_header_or_body() {
    let interrupted = incoming(&[CMD_SET_ADVERT_NAME, b'o', b'l', b'd']);
    let query = vec![CMD_DEVICE_QUERY, 3];
    let app_start = vec![CMD_APP_START, 3, 0, 0, 0, 0, 0, 0];
    for cut in 1..interrupted.len() {
        let mut parser = FrameParser::default();
        for &byte in &interrupted[..cut] {
            assert!(parser.push(byte).is_none());
        }
        assert!(parser.partial());
        // The USB tasks do this on endpoint failure and on a falling DTR edge.
        // This exercises the parser contract; their event wiring is platform-specific.
        parser.reset();
        assert!(!parser.partial());
        let frames: Vec<_> = incoming(&query)
            .into_iter()
            .chain(incoming(&app_start))
            .filter_map(|byte| parser.push(byte))
            .collect();
        assert_eq!(frames, vec![query.clone(), app_start.clone()], "interrupted after {cut} bytes");
        assert!(!parser.partial());
    }
}
