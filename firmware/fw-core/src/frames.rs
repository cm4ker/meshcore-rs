//! Companion frames between the transports (USB, BLE, TCP) and the main loop. Serial links use
//! upstream's framing: the app sends `<` + length (u16 LE) + frame, the radio answers `>` +
//! length + frame.

use alloc::vec::Vec;
use core::sync::atomic::AtomicBool;

use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::channel::Channel;
use meshcore::companion::MAX_FRAME_SIZE;

/// The transport a command frame came in on (its replies go back there).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Link {
    Usb,
    Ble,
    Tcp,
}

/// Command frames from any transport, for the main loop.
pub static FRAMES_IN: Channel<CriticalSectionRawMutex, (Link, Vec<u8>), 8> = Channel::new();
/// Frames for the TCP client.
pub static TCP_OUT: Channel<CriticalSectionRawMutex, Vec<u8>, 32> = Channel::new();
pub static TCP_CONNECTED: AtomicBool = AtomicBool::new(false);

/// Incremental parser for `<` frames.
#[derive(Default)]
pub struct FrameParser {
    state: u8,
    len: usize,
    buf: Vec<u8>,
}

impl FrameParser {
    /// In the middle of a frame.
    pub fn partial(&self) -> bool {
        self.state != 0
    }

    /// Drop a frame that stopped coming: a link that lost a byte would otherwise take the next
    /// frames for the rest of it.
    pub fn reset(&mut self) {
        self.state = 0;
        self.buf.clear();
    }

    pub fn push(&mut self, c: u8) -> Option<Vec<u8>> {
        match self.state {
            0 => {
                if c == b'<' {
                    self.state = 1;
                }
            }
            1 => {
                self.len = c as usize;
                self.state = 2;
            }
            2 => {
                self.len |= (c as usize) << 8;
                self.buf.clear();
                self.state = match self.len {
                    0 => 0,
                    1..=MAX_FRAME_SIZE => 3,
                    _ => 4, // discard the whole oversized frame, not just its tail
                };
            }
            3 => {
                self.buf.push(c);
                self.len -= 1;
                if self.len == 0 {
                    self.state = 0;
                    return Some(core::mem::take(&mut self.buf));
                }
            }
            _ => {
                // Consume its declared body so embedded '<' bytes cannot start a command.
                self.len -= 1;
                if self.len == 0 {
                    self.state = 0;
                }
            }
        }
        None
    }
}

/// `>` + length + frame.
pub fn encode(frame: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(frame.len() + 3);
    out.push(b'>');
    out.extend_from_slice(&(frame.len() as u16).to_le_bytes());
    out.extend_from_slice(frame);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use meshcore::companion::{Board, CMD_APP_START, CMD_DEVICE_QUERY, CMD_SET_ADVERT_NAME, Companion, CompanionPrefs};
    use meshcore::identity::LocalIdentity;
    use meshcore::mesh::MeshCtx;
    use meshcore::radio::RadioParams;

    fn incoming(frame: &[u8]) -> Vec<u8> {
        let mut bytes = alloc::vec![b'<'];
        bytes.extend_from_slice(&(frame.len() as u16).to_le_bytes());
        bytes.extend_from_slice(frame);
        bytes
    }

    #[test]
    fn oversized_frames_never_execute_a_truncated_command() {
        let mut parser = FrameParser::default();
        let mut companion = Companion::new(
            CompanionPrefs { node_name: "original".into(), ..Default::default() },
            Board::default(),
        );
        let mut ctx = MeshCtx::new(LocalIdentity::from_seed(&[1; 32]), [1; 16], RadioParams::default(), 0);
        let mut oversized = alloc::vec![CMD_SET_ADVERT_NAME];
        oversized.extend_from_slice(b"truncated command");
        oversized.resize(MAX_FRAME_SIZE + 1, 0);
        for byte in incoming(&oversized) {
            if let Some(frame) = parser.push(byte) {
                companion.handle_frame(&mut ctx, &frame);
            }
        }
        assert_eq!(companion.prefs.node_name, "original");
        assert!(!companion.take_effects().save_prefs);

        for byte in incoming(&[CMD_SET_ADVERT_NAME, b'o', b'k']) {
            if let Some(frame) = parser.push(byte) {
                companion.handle_frame(&mut ctx, &frame);
            }
        }
        assert_eq!(companion.prefs.node_name, "ok");
    }

    #[test]
    fn oversized_frame_body_is_not_reinterpreted_as_another_frame() {
        let mut parser = FrameParser::default();
        let valid = alloc::vec![b'<'; MAX_FRAME_SIZE];
        let mut oversized = alloc::vec![0; MAX_FRAME_SIZE + 1];
        oversized.extend_from_slice(&incoming(&[CMD_SET_ADVERT_NAME, b'x']));
        let stream = incoming(&oversized).into_iter().chain(incoming(&valid));
        let frames: Vec<_> = stream.filter_map(|byte| parser.push(byte)).collect();
        assert_eq!(frames, alloc::vec![valid]);
        assert!(!parser.partial());
    }

    #[test]
    fn a_new_usb_session_accepts_commands_after_an_incomplete_header_or_body() {
        let interrupted = incoming(&[CMD_SET_ADVERT_NAME, b'o', b'l', b'd']);
        let query = alloc::vec![CMD_DEVICE_QUERY, 3];
        let app_start = alloc::vec![CMD_APP_START, 3, 0, 0, 0, 0, 0, 0];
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
            assert_eq!(frames, alloc::vec![query.clone(), app_start.clone()], "interrupted after {cut} bytes");
            assert!(!parser.partial());
        }
    }
}

#[cfg(feature = "net")]
pub use tcp::tcp_server_task;

#[cfg(feature = "net")]
mod tcp {
    use embassy_futures::select::{Either, select};
    use embassy_net::Stack;
    use embassy_net::tcp::TcpSocket;
    use embassy_time::{Duration, Timer, with_timeout};
    use core::sync::atomic::Ordering;

    use super::{FRAMES_IN, FrameParser, Link, TCP_CONNECTED, TCP_OUT, encode};

    /// TCP server for one app at a time (upstream `SerialWifiInterface`, port 5000).
    #[embassy_executor::task]
    pub async fn tcp_server_task(stack: Stack<'static>, port: u16) {
        let mut rx_buf = [0u8; 1024];
        let mut tx_buf = [0u8; 2048];
        loop {
            stack.wait_config_up().await;
            let mut socket = TcpSocket::new(stack, &mut rx_buf, &mut tx_buf);
            // keep-alives let a vanished client (its FIN lost, e.g. on a flaky Wi-Fi) time out in a
            // minute instead of keeping the only listening socket busy
            socket.set_timeout(Some(Duration::from_secs(60)));
            socket.set_keep_alive(Some(Duration::from_secs(15)));
            if socket.accept(port).await.is_err() {
                Timer::after_secs(1).await;
                continue;
            }
            while TCP_OUT.try_receive().is_ok() {} // stale frames from an earlier client
            TCP_CONNECTED.store(true, Ordering::Relaxed);
            let mut parser = FrameParser::default();
            let mut buf = [0u8; 256];
            loop {
                match select(socket.read(&mut buf), TCP_OUT.receive()).await {
                    Either::First(Ok(n)) if n > 0 => {
                        for &c in &buf[..n] {
                            if let Some(f) = parser.push(c) {
                                FRAMES_IN.send((Link::Tcp, f)).await;
                            }
                        }
                    }
                    Either::First(_) => break, // closed or failed
                    Either::Second(frame) => {
                        if embedded_io_async::Write::write_all(&mut socket, &encode(&frame)).await.is_err() {
                            break;
                        }
                    }
                }
            }
            TCP_CONNECTED.store(false, Ordering::Relaxed);
            // a vanished client never acknowledges: flushing without a limit kept the port closed for
            // the socket timeout (10 minutes)
            socket.close();
            let _ = with_timeout(Duration::from_secs(2), socket.flush()).await;
            socket.abort();
            let _ = with_timeout(Duration::from_millis(500), socket.flush()).await;
        }
    }
}
