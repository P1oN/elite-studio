use super::*;
use crate::profile_io::{ProfileDevice, apply, read};
use elite_profiles::{
    ApplyRequest, DeviceSnapshot, Edit, Pages, Preview, Snapshot, decode_snapshot, page_order,
};

fn request() -> EditRequest {
    EditRequest {
        slot: 3,
        snapshot: serde_json::from_str(include_str!("../testdata/profiles-before.json")).unwrap(),
        edits: [
            ("P1", "key:9"),
            ("P2", "key:10"),
            ("P3", "key:8"),
            ("P4", "key:12"),
        ]
        .map(|(input, output)| Edit {
            input: input.into(),
            output: output.into(),
        })
        .into(),
    }
}

fn apply_request() -> ApplyRequest {
    ApplyRequest {
        device_id: "session-1".into(),
        request: request(),
    }
}

fn wire(value: &impl Serialize) -> String {
    serde_json::to_string(value).unwrap()
}

#[derive(Default)]
struct FakeDevice {
    pages: Pages,
    reads: Vec<u8>,
    writes: usize,
    fail_at_read: Option<usize>,
    fail_write: bool,
    corrupt_after_write: Option<u8>,
    active_pages: Vec<u8>,
    session: u64,
    fail_return: bool,
}

impl FakeDevice {
    fn from(snapshot: &Snapshot, session: u64) -> Self {
        Self {
            pages: decode_snapshot(snapshot).unwrap(),
            session,
            ..Self::default()
        }
    }
}

impl ProfileDevice for &mut FakeDevice {
    fn identity(&self) -> Result<String> {
        Ok(format!("session-{:x}", self.session))
    }

    fn read_page_status(&mut self, id: u8) -> Result<(Vec<u8>, bool)> {
        self.reads.push(id);
        if self.fail_at_read == Some(self.reads.len()) {
            bail!("USB disconnected")
        }
        Ok((self.pages[&id].clone(), self.active_pages.contains(&id)))
    }

    fn write_profile(&mut self, slot: u8, pages: &Pages) -> Result<()> {
        self.writes += 1;
        assert_eq!(slot, 3);
        assert_eq!(pages.len(), 4);
        for id in [0x24, 0x2a, 0x25, 0x2b] {
            self.pages.insert(id, pages[&id].clone());
            if self.fail_write {
                bail!("USB disconnected after first page")
            }
        }
        if let Some(id) = self.corrupt_after_write {
            self.pages.get_mut(&id).unwrap()[5] ^= 1;
        }
        Ok(())
    }

    fn finish(self) -> Result<String> {
        ensure!(!self.fail_return, "failed to return device");
        self.session += 1;
        Ok(format!("session-{:x}", self.session))
    }
}

fn no_device(_: Startup) -> Result<&'static mut FakeDevice> {
    panic!("request unexpectedly opened USB")
}

#[test]
fn malformed_payloads_and_protected_write_never_open_usb() {
    for raw in [
        "{",
        r#"{"slot":3,"snapshot":[],"edits":[],"other":true}"#,
        r#"{"slot":3,"snapshot":[],"edits":[]}{"slot":1}"#,
    ] {
        assert!(decode::<EditRequest>(raw).is_err());
    }
    let max = elite_profiles::MAX_REQUEST_BYTES;
    let mut limit = format!("\"{}\"", "я".repeat((max - 2) / 2));
    assert_eq!(limit.len(), max);
    assert!(decode::<String>(&limit).is_ok());
    limit.push(' ');
    assert!(decode::<String>(&limit).is_err());
    assert!(decode::<EditRequest>("").is_err());
    assert!(decode::<EditRequest>(&hex::encode(wire(&request()))).is_err());
    let envelope = serde_json::to_value(apply_request()).unwrap();
    let mut invalid = vec![envelope["request"].clone()];
    let mut missing_id = envelope.clone();
    missing_id["device_id"] = "".into();
    invalid.push(missing_id);
    for slot in [1, 2] {
        let mut protected = envelope.clone();
        protected["request"]["slot"] = slot.into();
        invalid.push(protected);
    }
    for location in [
        "",
        "/request",
        "/request/snapshot/0",
        "/request/snapshot/0/pages/0",
        "/request/edits/0",
    ] {
        let mut value = envelope.clone();
        value.pointer_mut(location).unwrap()["other"] = true.into();
        invalid.push(value);
    }
    for value in invalid {
        assert!(run(&["apply".into(), wire(&value)], io::sink(), no_device).is_err());
    }
}

#[test]
fn only_unambiguous_read_status_selects_an_active_slot() {
    let mut usb = FakeDevice::from(&request().snapshot, 1);
    for (ids, expected) in [
        (vec![], None),
        (vec![0x24, 0x2a, 0x25, 0x2b], Some(3)),
        (vec![0x24], None),
        (vec![0x24, 0x2a, 0x25, 0x2b, 0x20], None),
        (vec![0x20, 0x26, 0x21, 0x27, 0x24, 0x2a, 0x25, 0x2b], None),
    ] {
        usb.active_pages = ids;
        assert_eq!(read(&mut usb).unwrap().active_slot, expected);
    }
}

#[test]
fn apply_matches_all_twelve_pages_on_the_same_handle() {
    let req = apply_request();
    let snapshot = &req.request.snapshot;
    let mut usb = FakeDevice::from(snapshot, 1);
    let written = apply(&req, || Ok(&mut usb)).unwrap();
    assert_eq!(written.snapshot, plan(&req.request).unwrap().expected);
    let order: Vec<_> = (1..=3).flat_map(page_order).collect();
    assert_eq!(usb.reads, order.repeat(2));
    assert_eq!(usb.writes, 1);

    for id in order {
        let mut usb = FakeDevice::from(snapshot, 1);
        usb.pages.get_mut(&id).unwrap()[6] ^= 1;
        assert!(apply(&req, || Ok(&mut usb)).is_err());
        assert_eq!(usb.writes, 0);

        let mut usb = FakeDevice::from(snapshot, 1);
        usb.corrupt_after_write = Some(id);
        assert!(apply(&req, || Ok(&mut usb)).is_err());
        assert_eq!(usb.writes, 1);
    }
}

#[test]
fn partial_writes_and_disconnections_do_not_retry() {
    let req = apply_request();
    for (fail_at_read, fail_write, writes, message) in [
        (Some(2), false, 0, "перед записью"),
        (None, true, 1, "запись прервана"),
        (Some(15), false, 1, "после записи"),
    ] {
        let mut usb = FakeDevice::from(&req.request.snapshot, 1);
        usb.fail_at_read = fail_at_read;
        usb.fail_write = fail_write;
        let error = apply(&req, || Ok(&mut usb)).unwrap_err();
        assert!(error.to_string().contains(message));
        assert_eq!(usb.writes, writes);
    }
}

#[test]
fn preview_is_offline_and_read_and_apply_bind_to_the_device_after_release() {
    let req = request();
    let mut usb = FakeDevice::from(&req.snapshot, 10);
    let mut bytes = Vec::new();
    run(&["read".into()], &mut bytes, |startup| {
        assert!(startup == Startup::EarlyInit);
        Ok(&mut usb)
    })
    .unwrap();
    let initial: DeviceSnapshot = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(initial.snapshot, req.snapshot);
    assert_eq!(initial.device_id, "session-b");

    bytes.clear();
    run(&["preview".into(), wire(&req)], &mut bytes, no_device).unwrap();
    let expected = plan(&req).unwrap();
    let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(json.as_object().unwrap().len(), 3);
    assert!(json.get("assignments").is_none());
    assert_eq!(
        serde_json::from_slice::<Preview>(&bytes).unwrap(),
        expected.preview
    );

    let apply = ApplyRequest {
        request: req,
        device_id: initial.device_id,
    };
    let args = ["apply".into(), wire(&apply)];
    let mut other = FakeDevice::from(&initial.snapshot, 99);
    let error = run(&args, io::sink(), |_| Ok(&mut other)).unwrap_err();
    assert!(error.to_string().contains("контроллер изменился"));
    assert!(other.reads.is_empty());
    assert_eq!(other.writes, 0);

    bytes.clear();
    run(&args, &mut bytes, |startup| {
        assert!(startup == Startup::Listen);
        Ok(&mut usb)
    })
    .unwrap();
    let after: DeviceSnapshot = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(after.device_id, "session-c");
    assert_eq!(after.snapshot, expected.expected);
}

#[test]
fn failed_release_never_publishes_usb_success() {
    let req = apply_request();
    for args in [vec!["read".into()], vec!["apply".into(), wire(&req)]] {
        let mut usb = FakeDevice::from(&req.request.snapshot, 1);
        usb.fail_return = true;
        let mut output = vec![];
        let err = run(&args, &mut output, |_| Ok(&mut usb)).unwrap_err();
        assert_eq!(err.to_string(), "failed to return device");
        assert!(output.is_empty());
    }
}
