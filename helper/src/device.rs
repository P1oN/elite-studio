use crate::diagnostics::{event, timed};
use crate::protocol::{self, COMMIT, CONFIG, INIT, NEEDS_ACK, POWER, Packet, READ, SYSTEM, WRITE};
use anyhow::{Result, bail, ensure};
use elite_profiles::{WRITABLE_SLOT, page_order, page_size};
use std::{
    collections::BTreeMap,
    fmt, thread,
    time::{Duration, Instant},
};

#[path = "usb.rs"]
pub(crate) mod usb;

const TIMEOUT: Duration = Duration::from_secs(1);

#[derive(Debug)]
struct ReplyTimeout(u8);

impl fmt::Display for ReplyTimeout {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Контроллер не ответил на запрос {:02x}", self.0)
    }
}

impl std::error::Error for ReplyTimeout {}

// Reply sequence numbers belong to the device. When a READ is resent, either
// reply could arrive later. A standalone scan never visits the same page again.
pub(crate) fn standalone_read_page(
    page: u8,
    mut read: impl FnMut() -> Result<(Vec<u8>, bool)>,
) -> Result<(Vec<u8>, bool)> {
    match read() {
        Err(error) if error.is::<ReplyTimeout>() => {
            timed("usb.read_retry", usize::from(page), read)
        }
        result => result,
    }
}

pub(crate) trait InterruptIo {
    fn read(&mut self, bytes: &mut [u8; 64], timeout: Duration) -> Result<Option<usize>>;
    fn read_reports(&mut self, bytes: &mut [u8; 64], timeout: Duration) -> Result<Option<usize>> {
        self.read(bytes, timeout)
    }
    fn write(&mut self, bytes: &[u8]) -> Result<()>;
}

// A single owner sends one request at a time. Input and system frames can interleave
// with replies on the same IN endpoint and must be acknowledged during that wait.
pub(crate) struct Session<T> {
    io: T,
    sequence: u8,
}
pub(crate) type Usb = Session<usb::Native>;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Startup {
    EarlyInit,
    Listen,
}

impl Usb {
    pub(crate) fn open(startup: Startup) -> Result<Self> {
        // Opening and the initial handshake may retry before any profile operation.
        for attempt in 1..=4 {
            let result = timed("usb.open", attempt, usb::Native::open).and_then(|io| {
                let mut session = Self { io, sequence: 0 };
                let startup = if attempt == 1 {
                    startup
                } else {
                    Startup::Listen
                };
                timed("usb.handshake", attempt, || session.handshake(startup))?;
                Ok(session)
            });
            match result {
                Err(error) if attempt < 4 && !error.is::<usb::ControllerCount>() => {
                    thread::sleep(Duration::from_millis(500));
                }
                result => return result,
            }
        }
        unreachable!()
    }

    pub(crate) fn identity(&self) -> Result<String> {
        self.io.identity()
    }

    pub(crate) fn finish(mut self) -> Result<String> {
        self.io.release()?;
        self.io.returned_identity()
    }
}

impl<T: InterruptIo> Session<T> {
    fn send(&mut self, command: u8, flags: u8, payload: &[u8]) -> Result<()> {
        self.sequence = self.sequence.wrapping_add(1).max(1);
        self.io
            .write(&protocol::frame(command, flags, self.sequence, payload))
    }

    // Wait for a valid frame, ACKing every requested frame. A complete USB transfer
    // can carry padding. A frame claiming missing bytes can never satisfy a request.
    fn receive(&mut self, timeout: Duration, request: Option<&[u8]>) -> Result<Option<Vec<u8>>> {
        let deadline = Instant::now() + timeout;
        let mut buffer = [0; 64];
        while let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
            let Some(size) = self.io.read(&mut buffer, remaining)? else {
                return Ok(None);
            };
            let mut bytes = &buffer[..size];
            let mut answer = None;
            while bytes.iter().any(|byte| *byte != 0) {
                let packet = match Packet::parse(bytes) {
                    Ok(packet) => packet,
                    // Out-of-scope unsolicited messages may use multi-fragment GIP framing.
                    Err(_) if bytes.first() != Some(&CONFIG) => break,
                    Err(error) => return Err(error),
                };
                bytes = &bytes[packet.frame_size..];
                if let Some(ack) = packet.ack() {
                    self.io.write(&ack)?;
                }
                if request.is_some_and(|r| r.first() == Some(&READ))
                    && packet.command == CONFIG
                    && matches!(packet.payload, [] | [READ] | [READ, _])
                {
                    bail!("Усечённый ответ READ");
                }
                if answer.is_none() && request.is_none_or(|request| packet.answers(request)) {
                    answer = Some(packet.payload.to_vec());
                }
            }
            if answer.is_some() {
                return Ok(answer);
            }
        }
        Ok(None)
    }

    fn exchange(&mut self, request: &[u8], timeout: Duration) -> Result<Vec<u8>> {
        self.send(CONFIG, NEEDS_ACK, request)?;
        let start = Instant::now();
        self.receive(timeout, Some(request))?.ok_or_else(|| {
            if let [READ, page, _] = *request {
                event(
                    "usb.read_timeout",
                    "timeout",
                    start.elapsed(),
                    usize::from(page),
                );
            }
            ReplyTimeout(request[0]).into()
        })
    }

    fn init(&mut self, timeout: Duration) -> Result<()> {
        let reply = self.exchange(&[INIT, 0], timeout)?;
        ensure!(
            reply == [INIT, 0],
            "Контроллер отклонил INIT: {:02x?}",
            reply
        );
        Ok(())
    }

    fn handshake(&mut self, startup: Startup) -> Result<()> {
        let (mut power_needed, mut attempt) = match startup {
            Startup::EarlyInit => {
                // The read scan has no subsequent INIT to confuse with a late reply.
                // Normal replies took 10–12 ms in the USB log. Bound the probe on a
                // sleeping controller before using the ordinary POWER/INIT sequence.
                match timed("usb.handshake_init", 1, || {
                    self.init(Duration::from_millis(50))
                }) {
                    Ok(()) => return Ok(()),
                    Err(error) if error.is::<ReplyTimeout>() => (true, 1),
                    Err(error) => return Err(error),
                }
            }
            Startup::Listen => (
                self.receive(Duration::from_millis(1500), None)?.is_none(),
                0,
            ),
        };
        let deadline = Instant::now() + Duration::from_secs(6);
        loop {
            if power_needed {
                // A just-enumerated device may ignore POWER until its firmware boots.
                let _ = self.send(POWER, SYSTEM, &[0]);
                thread::sleep(Duration::from_millis(100));
            }
            attempt += 1;
            match timed("usb.handshake_init", attempt, || {
                self.init(Duration::from_millis(700))
            }) {
                Ok(()) => return Ok(()),
                Err(error) if Instant::now() >= deadline => {
                    return Err(error.context("Контроллер не завершил начальный обмен"));
                }
                Err(_) => power_needed = true,
            }
        }
    }

    fn commit(&mut self) -> Result<()> {
        let reply = self.exchange(&[COMMIT], TIMEOUT)?;
        ensure!(
            protocol::valid_commit(&reply),
            "Неожиданный ответ COMMIT: {:02x?}",
            reply
        );
        Ok(())
    }

    pub(crate) fn read_page_status(&mut self, page: u8) -> Result<(Vec<u8>, bool)> {
        ensure!(
            (0x20..=0x2b).contains(&page),
            "Неизвестная страница {page:02x}"
        );
        let size = page_size(page);
        let reply = self.exchange(&[READ, page, size as u8], TIMEOUT)?;
        let [READ, status @ (0 | 0x80), got, len, data @ ..] = reply.as_slice() else {
            bail!("Неожиданный ответ READ: {:02x?}", reply);
        };
        ensure!(
            *got == page && usize::from(*len) == size && data.len() == size,
            "Неверные данные страницы {page:02x}"
        );
        Ok((data.to_vec(), *status == 0x80))
    }

    pub(crate) fn write_profile(&mut self, slot: u8, pages: &BTreeMap<u8, Vec<u8>>) -> Result<()> {
        ensure!(slot == WRITABLE_SLOT, "запись разрешена только в слот 3");
        let order = page_order(WRITABLE_SLOT);
        ensure!(
            pages.len() == order.len(),
            "требуются ровно четыре страницы слота 3"
        );
        for id in order {
            ensure!(
                pages
                    .get(&id)
                    .is_some_and(|bytes| bytes.len() == page_size(id)),
                "неверная длина страницы {id:02x}"
            );
        }

        timed("usb.begin_write", 0, || self.commit())?;
        for id in order {
            let data = &pages[&id];
            let mut request = vec![WRITE, id, data.len() as u8];
            request.extend_from_slice(data);
            timed("usb.write_page", usize::from(id), || -> Result<()> {
                let reply = self.exchange(&request, TIMEOUT)?;
                ensure!(
                    matches!(reply.as_slice(), [WRITE, 0 | 0x80, page] if *page == id),
                    "Неожиданный ответ WRITE для страницы {id:02x}: {:02x?}",
                    reply
                );
                Ok(())
            })?;
        }
        timed("usb.finalize_init", 0, || self.init(TIMEOUT))?;
        timed("usb.finalize_commit", 0, || self.commit())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;

    #[derive(Default)]
    struct Replay {
        received: VecDeque<Vec<u8>>,
        sent: Vec<Vec<u8>>,
        fail_send: bool,
        fail_receive: bool,
    }
    impl InterruptIo for Replay {
        fn read(&mut self, bytes: &mut [u8; 64], _: Duration) -> Result<Option<usize>> {
            ensure!(!self.fail_receive, "USB disconnected");
            let Some(next) = self.received.pop_front() else {
                return Ok(None);
            };
            if next.is_empty() {
                return Ok(None);
            }
            bytes[..next.len()].copy_from_slice(&next);
            Ok(Some(next.len()))
        }
        fn write(&mut self, bytes: &[u8]) -> Result<()> {
            self.sent.push(bytes.to_vec());
            ensure!(!self.fail_send, "USB send failed");
            Ok(())
        }
    }
    fn session(packets: impl IntoIterator<Item = Vec<u8>>) -> Session<Replay> {
        Session {
            io: Replay {
                received: packets.into_iter().collect(),
                ..Replay::default()
            },
            sequence: 0,
        }
    }
    fn slot_three() -> BTreeMap<u8, Vec<u8>> {
        page_order(3).map(|id| (id, vec![id; page_size(id)])).into()
    }

    fn read_reply(id: u8) -> Vec<u8> {
        let size = page_size(id) as u8;
        let mut payload = vec![READ, 0, id, size];
        payload.resize(usize::from(size) + 4, id);
        protocol::frame(CONFIG, 0, 0x15, &payload)
    }

    #[test]
    fn standalone_read_retries_one_missing_reply_and_skips_late_duplicate() {
        let page = 0x29;
        let next = 0x24;
        let mut scan = session([vec![], read_reply(page), read_reply(page), read_reply(next)]);
        assert_eq!(
            standalone_read_page(page, || scan.read_page_status(page))
                .unwrap()
                .0,
            vec![page; page_size(page)]
        );
        assert_eq!(
            standalone_read_page(next, || scan.read_page_status(next))
                .unwrap()
                .0,
            vec![next; page_size(next)]
        );
        assert_eq!(
            scan.io
                .sent
                .iter()
                .map(|frame| frame[5])
                .collect::<Vec<_>>(),
            [page, page, next]
        );

        let mut silent = session([]);
        assert!(standalone_read_page(page, || silent.read_page_status(page)).is_err());
        assert_eq!(silent.io.sent.len(), 2);
        let mut verification = session([vec![], read_reply(page)]);
        assert!(verification.read_page_status(page).is_err());
        assert_eq!(verification.io.sent.len(), 1);
    }

    #[test]
    fn standalone_read_rejects_invalid_frames_and_io_errors_without_retry() {
        let page = 0x29;
        for bad in [
            vec![CONFIG, 0, 1, 6, READ, 0, page],
            protocol::frame(CONFIG, 0, 1, &[READ, 0x80]),
            protocol::frame(CONFIG, 0, 1, &[READ, 3, page, 0]),
            protocol::frame(CONFIG, 0, 1, &[READ, 0, page, 43]),
        ] {
            let mut scan = session([bad, read_reply(page)]);
            assert!(standalone_read_page(page, || scan.read_page_status(page)).is_err());
            assert_eq!(scan.io.sent.len(), 1);
        }
        for (fail_send, fail_receive) in [(true, false), (false, true)] {
            let mut scan = session([]);
            scan.io.fail_send = fail_send;
            scan.io.fail_receive = fail_receive;
            assert!(standalone_read_page(page, || scan.read_page_status(page)).is_err());
            assert_eq!(scan.io.sent.len(), 1);
        }
    }

    #[test]
    fn write_transaction_never_replays_a_command_on_timeout() {
        let commit = protocol::frame(CONFIG, 0, 1, &[COMMIT, 0, 0x24]);
        let mut replies = vec![commit.clone()];
        replies.extend(page_order(3).map(|id| protocol::frame(CONFIG, 0, 1, &[WRITE, 0, id])));
        replies.extend([protocol::frame(CONFIG, 0, 1, &[INIT, 0]), commit]);
        for i in 0..replies.len() {
            let mut missing = replies.clone();
            missing.insert(i, vec![]);
            let mut write = session(missing);
            assert!(write.write_profile(3, &slot_three()).is_err());
            assert_eq!(write.io.sent.len(), i + 1);
        }
    }
    #[test]
    fn handshake_powers_silent_devices_and_acknowledges_talking_ones() {
        let init_reply = vec![CONFIG, 0, 74, 2, INIT, 0];
        let mut silent = session([vec![], init_reply.clone()]);
        silent.handshake(Startup::Listen).unwrap();
        assert_eq!(
            silent.io.sent,
            [
                vec![POWER, SYSTEM, 1, 1, 0],
                vec![CONFIG, NEEDS_ACK, 2, 2, INIT, 0]
            ]
        );
        let mut talking = session([vec![0x0c, 0x30, 0x73, 1, 0], init_reply]);
        talking.handshake(Startup::Listen).unwrap();
        assert_eq!(
            talking.io.sent,
            [
                vec![1, SYSTEM, 0x73, 9, 0, 0x0c, SYSTEM, 1, 0, 0, 0, 0, 0],
                vec![CONFIG, NEEDS_ACK, 1, 2, INIT, 0]
            ]
        );
    }

    #[test]
    fn responds_to_config_after_input_in_the_same_transfer() {
        let input = protocol::frame(0x20, NEEDS_ACK, 1, &[2, 0]);
        let init = protocol::frame(CONFIG, 0, 74, &[INIT, 0]);
        let mut usb = session([[input, init, vec![0; 5]].concat()]);
        usb.handshake(Startup::EarlyInit).unwrap();
        assert_eq!(usb.io.sent.len(), 2);
    }

    #[test]
    fn early_init_accepts_a_quiet_ready_device_and_acks_interleaved_input() {
        let init = protocol::frame(CONFIG, 0, 74, &[INIT, 0]);
        let input = protocol::frame(0x0c, SYSTEM | NEEDS_ACK, 0x73, &[0]);
        let ack = Packet::parse(&input).unwrap().ack().unwrap();
        for talking in [false, true] {
            let frames = talking
                .then_some(input.clone())
                .into_iter()
                .chain([init.clone()]);
            let mut usb = session(frames);
            usb.handshake(Startup::EarlyInit).unwrap();
            let mut expected = vec![protocol::frame(CONFIG, NEEDS_ACK, 1, &[INIT, 0])];
            if talking {
                expected.push(ack.clone());
            }
            assert_eq!(usb.io.sent, expected);
            assert!(usb.io.received.is_empty());
        }
    }

    #[test]
    fn late_init_reply_after_wakeup_cannot_complete_the_first_read() {
        let init = protocol::frame(CONFIG, 0, 74, &[INIT, 0]);
        let page = 0x20;
        let mut usb = session([vec![], init.clone(), init, read_reply(page)]);
        usb.handshake(Startup::EarlyInit).unwrap();
        assert_eq!(
            usb.read_page_status(page).unwrap().0,
            vec![page; page_size(page)]
        );
        assert!(usb.io.received.is_empty());
    }

    #[test]
    fn cold_device_ignores_init_and_first_power_until_firmware_is_ready() {
        // Model a boot crossing the first POWER attempt. Queue an INIT reply
        // only in response to an actual request after a successful wake.
        #[derive(Default)]
        struct Booting {
            power: usize,
            init: usize,
            reply: Option<Vec<u8>>,
        }
        impl InterruptIo for Booting {
            fn write(&mut self, bytes: &[u8]) -> Result<()> {
                match bytes {
                    [POWER, SYSTEM, _, 1, 0] => self.power += 1,
                    [CONFIG, NEEDS_ACK, _, 2, INIT, 0] => {
                        self.init += 1;
                        if self.power >= 2 {
                            self.reply = Some(protocol::frame(CONFIG, 0, 74, &[INIT, 0]));
                        }
                    }
                    _ => panic!("unexpected command {bytes:02x?}"),
                }
                Ok(())
            }

            fn read(&mut self, bytes: &mut [u8; 64], _: Duration) -> Result<Option<usize>> {
                Ok(self.reply.take().map(|reply| {
                    bytes[..reply.len()].copy_from_slice(&reply);
                    reply.len()
                }))
            }
        }
        let mut usb = Session {
            io: Booting::default(),
            sequence: 0,
        };
        usb.handshake(Startup::EarlyInit).unwrap();
        assert_eq!((usb.io.init, usb.io.power), (3, 2));
    }

    #[test]
    fn captured_commit_and_writes_accept_active_and_inactive_status() {
        let commit = vec![0x4d, 0x00, 0x2e, 0x03, 0x03, 0x80, 0x24];
        let mut replies = vec![commit.clone(), vec![0x20, 0x30, 0xc1, 1, 0]];
        for (i, id) in page_order(3).into_iter().enumerate() {
            replies.push(vec![
                0x4d,
                0,
                0x40 + i as u8,
                3,
                WRITE,
                if i % 2 == 0 { 0 } else { 0x80 },
                id,
            ]);
        }
        replies.extend([vec![0x4d, 0, 0xe1, 2, INIT, 0], commit]);
        let mut session = session(replies);
        let pages = slot_three();
        session.write_profile(3, &pages).unwrap();
        let sent = &session.io.sent;
        assert_eq!(sent.len(), 8);
        assert_eq!(sent[0], [CONFIG, NEEDS_ACK, 1, 1, COMMIT]);
        assert_eq!(sent[2], [1, 0x20, 0xc1, 9, 0, 0x20, 0x20, 1, 0, 0, 0, 0, 0]);
        for (i, (index, id)) in [(1, 0x24), (3, 0x2a), (4, 0x25), (5, 0x2b)]
            .into_iter()
            .enumerate()
        {
            let size = page_size(id) as u8;
            assert_eq!(
                sent[index][..7],
                [CONFIG, NEEDS_ACK, 2 + i as u8, 3 + size, WRITE, id, size]
            );
            assert_eq!(sent[index][7..], pages[&id]);
        }
        assert_eq!(sent[6], [CONFIG, NEEDS_ACK, 6, 2, INIT, 0]);
        assert_eq!(sent[7], [CONFIG, NEEDS_ACK, 7, 1, COMMIT]);
    }

    #[test]
    fn incomplete_or_failed_commit_never_sends_page_and_failed_write_stops() {
        for reply in [
            vec![COMMIT, 0],
            vec![COMMIT, 0x80],
            vec![COMMIT, 1, 0x24],
            vec![COMMIT, 0x80, 0x25],
        ] {
            let mut session = session([protocol::frame(CONFIG, 0, 0x30, &reply)]);
            assert!(session.write_profile(3, &slot_three()).is_err());
            assert_eq!(session.io.sent.len(), 1);
        }
        let mut session = session([
            vec![CONFIG, 0, 1, 3, COMMIT, 0x80, 0x20],
            vec![CONFIG, 0, 2, 3, WRITE, 1, 0x24],
        ]);
        assert!(session.write_profile(3, &slot_three()).is_err());
        assert_eq!(session.io.sent.len(), 2);
    }

    #[test]
    fn protected_or_malformed_pages_make_no_usb_requests() {
        let mut session = session([]);
        let mut pages = slot_three();
        for slot in [0, 1, 2, 4] {
            assert!(session.write_profile(slot, &pages).is_err());
        }
        pages.remove(&0x2a);
        pages.insert(0x22, vec![0; 56]);
        assert!(session.write_profile(3, &pages).is_err());
        pages.remove(&0x22);
        pages.insert(0x2a, vec![0; 55]);
        assert!(session.write_profile(3, &pages).is_err());
        assert!(session.io.sent.is_empty());
    }

    #[test]
    fn truncated_init_and_read_length_never_succeed() {
        let mut truncated = session([vec![CONFIG, NEEDS_ACK, 9, 3, INIT, 0]]);
        assert!(truncated.init(TIMEOUT).is_err());
        assert_eq!(truncated.io.sent.len(), 1);
        let mut incomplete = session([vec![CONFIG, 0, 11, 4, READ, 0x80, 0x24, 56]]);
        assert!(incomplete.read_page_status(0x24).is_err());
        let mut read = vec![READ, 0x80, 0x24, 56];
        read.extend([0xff; 56]);
        let mut session = session([
            protocol::frame(CONFIG, 0, 0x80, &[READ, 0, 0x22, 0]),
            protocol::frame(CONFIG, NEEDS_ACK, 0x81, &read),
        ]);
        assert_eq!(
            session.read_page_status(0x24).unwrap(),
            (vec![0xff; 56], true)
        );
        assert_eq!(
            session.io.sent[1],
            [1, 0x20, 0x81, 9, 0, CONFIG, 0, 60, 0, 0, 0, 0, 0]
        );
    }
}
