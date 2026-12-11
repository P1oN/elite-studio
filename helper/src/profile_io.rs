use std::collections::BTreeMap;

use anyhow::{Context, Result, ensure};
use elite_profiles::{
    ApplyRequest, DeviceSnapshot, Page, Profile, Snapshot, WRITABLE_SLOT, page_order, page_size,
    plan_for_write,
};

use crate::device::{Usb, standalone_read_page};
use crate::diagnostics::timed;

pub(crate) trait ProfileDevice {
    fn identity(&self) -> Result<String>;
    fn read_page_status(&mut self, id: u8) -> Result<(Vec<u8>, bool)>;
    fn write_profile(&mut self, slot: u8, pages: &BTreeMap<u8, Vec<u8>>) -> Result<()>;
    fn finish(self) -> Result<String>;
}

impl ProfileDevice for Usb {
    fn identity(&self) -> Result<String> {
        Usb::identity(self)
    }

    fn read_page_status(&mut self, id: u8) -> Result<(Vec<u8>, bool)> {
        Usb::read_page_status(self, id)
    }

    fn write_profile(&mut self, slot: u8, pages: &BTreeMap<u8, Vec<u8>>) -> Result<()> {
        Usb::write_profile(self, slot, pages)
    }

    fn finish(self) -> Result<String> {
        Usb::finish(self)
    }
}

fn read_pages(
    mut read: impl FnMut(u8) -> Result<(Vec<u8>, bool)>,
) -> Result<(Snapshot, Option<u8>)> {
    let mut snapshot = Vec::with_capacity(3);
    let mut active_slot = None;
    let mut ambiguous = false;
    for slot in 1..=3 {
        let mut pages = Vec::with_capacity(4);
        let mut active_pages = 0;
        for id in page_order(slot) {
            let (bytes, active) =
                read(id).with_context(|| format!("слот {slot}, страница {id:02x}"))?;
            ensure!(
                bytes.len() == page_size(id),
                "слот {slot}, страница {id:02x}: неверная длина {}",
                bytes.len()
            );
            active_pages += u8::from(active);
            pages.push(Page {
                page_id: format!("{id:02x}"),
                hex: hex::encode(bytes),
            });
        }
        match active_pages {
            0 => {}
            4 if active_slot.is_none() => active_slot = Some(slot),
            _ => ambiguous = true,
        }
        snapshot.push(Profile { slot, pages });
    }
    Ok((snapshot, if ambiguous { None } else { active_slot }))
}

fn finish(
    device: impl ProfileDevice,
    snapshot: Snapshot,
    active_slot: Option<u8>,
) -> Result<DeviceSnapshot> {
    // Darwin can publish a new session ID when the released controller returns to the OS.
    let device_id = timed("usb.finish", 0, || device.finish())?;
    ensure!(
        !device_id.is_empty(),
        "не удалось определить идентификатор USB-контроллера"
    );
    Ok(DeviceSnapshot {
        snapshot,
        active_slot,
        device_id,
    })
}

pub(crate) fn read(mut device: impl ProfileDevice) -> Result<DeviceSnapshot> {
    let (snapshot, active_slot) = timed("usb.read_snapshot", 12, || {
        read_pages(|id| standalone_read_page(id, || device.read_page_status(id)))
    })?;
    finish(device, snapshot, active_slot)
}

#[derive(Debug)]
pub(crate) struct BeforeWrite(pub(crate) anyhow::Error);

impl std::fmt::Display for BeforeWrite {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:#}", self.0)
    }
}

impl std::error::Error for BeforeWrite {}

pub(crate) fn apply<D: ProfileDevice>(
    apply: &ApplyRequest,
    open: impl FnOnce() -> Result<D>,
) -> Result<DeviceSnapshot> {
    let (mut device, planned) = preflight(apply, open).map_err(BeforeWrite)?;

    device
        .write_profile(WRITABLE_SLOT, &planned.pages)
        .context("запись прервана. Состояние профиля не подтверждено")?;
    let (after, active_slot) = timed("usb.check_result", 12, || -> Result<_> {
        let (after, active_slot) = read_pages(|id| device.read_page_status(id))
            .context("не удалось сверить все три слота после записи")?;
        for (slot, expected) in after.iter().zip(&planned.expected) {
            ensure!(
                slot == expected,
                "слот {} после записи побайтно не совпал с ожидаемым состоянием",
                slot.slot
            );
        }
        Ok((after, active_slot))
    })?;
    finish(device, after, active_slot)
}

fn preflight<D: ProfileDevice>(
    apply: &ApplyRequest,
    open: impl FnOnce() -> Result<D>,
) -> Result<(D, elite_profiles::WritePlan)> {
    ensure!(
        !apply.device_id.is_empty(),
        "не указан идентификатор USB-контроллера"
    );
    let request = &apply.request;
    let planned = plan_for_write(request)?;
    let mut device = open()?;
    timed("usb.check_identity", 0, || -> Result<()> {
        ensure!(
            device.identity()? == apply.device_id,
            "USB-контроллер изменился после чтения. Считайте профили заново."
        );
        Ok(())
    })?;
    timed("usb.check_source", 12, || -> Result<()> {
        let (current, _) = read_pages(|id| device.read_page_status(id))
            .context("не удалось перечитать настройки перед записью")?;
        ensure!(
            current == request.snapshot,
            "содержимое контроллера изменилось после предпросмотра. Прочитайте его снова"
        );
        Ok(())
    })?;
    Ok((device, planned))
}
