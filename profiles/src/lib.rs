//! Profile snapshots, decoded assignments and deterministic edits for the Elite Series 2.
mod model;
pub use model::*;

use std::collections::BTreeMap;

use anyhow::{Context, Result, bail, ensure};

pub const WRITABLE_SLOT: u8 = 3;
pub const MAX_REQUEST_BYTES: usize = 6_000;
const KEYBOARD_MASK: [u8; 2] = [0xc0, 0x03];
const KEYBOARD_MASK_RANGE: std::ops::Range<usize> = 53..55;
const SUPPORTED_PAGE_FLAGS: [u8; 2] = [0x10, 0x11];
// Input index + 1 is its byte offset. Gamepad output codes 4..=15 name inputs at those indices.
const INPUTS: [&str; 16] = [
    "P1",
    "P2",
    "P3",
    "P4",
    "A",
    "B",
    "X",
    "Y",
    "D-pad Up",
    "D-pad Down",
    "D-pad Left",
    "D-pad Right",
    "LB",
    "RB",
    "LS click",
    "RS click",
];
const NON_PADDLE_REASON: &str = "Для этой кнопки формат клавиатурных назначений не подтверждён";
const KEYBOARD_SOURCE_REASON: &str = "Формат исходной раскладки не подтверждён для клавиатурных назначений. Для первого F-профиля нужны известные коды всех кнопок и лепестков.";
const BOOTSTRAP_WRITE_RESTRICTION: &str = "Первый F-профиль доступен только для предпросмотра. Запись на контроллер не подтверждена аппаратными испытаниями.";

pub type Pages = BTreeMap<u8, Vec<u8>>;

/// The write order for a hardware slot (1–3): standard and Shift mappings, then curves.
pub fn page_order(slot: u8) -> [u8; 4] {
    assert!((1..=3).contains(&slot));
    let base = 0x20 + (slot - 1) * 2;
    [base, base + 6, base + 1, base + 7]
}

/// Payload length of a profile page in the controller's 0x20–0x2b range.
pub fn page_size(page: u8) -> usize {
    if page & 1 == 0 { 56 } else { 43 }
}

pub fn decode_snapshot(snapshot: &[Profile]) -> Result<Pages> {
    ensure!(snapshot.len() == 3, "снимок должен содержать три слота");
    let mut pages = Pages::new();
    for (slot, profile) in (1..=3).zip(snapshot) {
        ensure!(
            profile.slot == slot && profile.pages.len() == 4,
            "неверный формат слота {slot} в снимке"
        );
        for (id, page) in page_order(slot).into_iter().zip(&profile.pages) {
            // Canonical lowercase hex makes equality of snapshots equivalent to byte equality.
            ensure!(
                page.page_id == format!("{id:02x}")
                    && page.hex.len() == page_size(id) * 2
                    && page
                        .hex
                        .bytes()
                        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
                "неверный формат страницы {id:02x} в снимке"
            );
            pages.insert(id, hex::decode(&page.hex)?);
        }
    }
    Ok(pages)
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum Mode {
    Gamepad,
    Keyboard,
    Unknown,
}

fn mode(mapping: &[u8]) -> Mode {
    if mapping[17..28] != [0; 11] {
        return Mode::Unknown;
    }
    match mapping[KEYBOARD_MASK_RANGE] {
        [0, 0] => Mode::Gamepad,
        [0xc0, 0x03]
            if mapping[1..5]
                .iter()
                .all(|code| (0x3a..=0x45).contains(code)) =>
        {
            Mode::Keyboard
        }
        _ => Mode::Unknown,
    }
}

fn has_alternate_keyboard_marker(mapping: &[u8]) -> bool {
    // The upstream 5.17 format uses this bit as a keyboard marker. Its
    // interaction with the layout recognized by mode() is unverified.
    mapping[55] & 0x80 != 0
}

fn is_keyboard_reference(mapping: &[u8]) -> bool {
    SUPPORTED_PAGE_FLAGS.contains(&mapping[0])
        && mode(mapping) == Mode::Keyboard
        && !has_alternate_keyboard_marker(mapping)
}

fn keyboard_reference_count(pages: &Pages) -> usize {
    (1..=3)
        .filter(|&slot| is_keyboard_reference(&pages[&page_order(slot)[0]]))
        .count()
}

fn standard_restriction(slot: u8, pages: &Pages) -> Option<String> {
    if slot != WRITABLE_SLOT {
        return Some("Слоты 1 и 2 доступны только для чтения".into());
    }
    let order = page_order(slot);
    for id in order {
        let flags = pages[&id][0];
        if !SUPPORTED_PAGE_FLAGS.contains(&flags) {
            return Some(format!(
                "У страницы {id:02X} неизвестные флаги 0x{flags:02X}"
            ));
        }
    }
    let standard = &pages[&order[0]];
    if has_alternate_keyboard_marker(standard) {
        return Some(
            "В стандартной раскладке обнаружен альтернативный клавиатурный маркер в байте 55"
                .into(),
        );
    }
    (mode(standard) == Mode::Unknown).then(|| {
        "Стандартная раскладка использует неподтверждённый формат клавиатурных назначений".into()
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mapping {
    Pad(u8),
    FunctionKey(u8),
    Unknown(u8),
}

impl Mapping {
    fn read(code: u8, index: usize, mode: Mode) -> Self {
        if mode == Mode::Keyboard && index < 4 {
            Self::FunctionKey(code - 0x39)
        } else if mode != Mode::Unknown && matches!(code, 0 | 4..=15) {
            Self::Pad(code)
        } else {
            Self::Unknown(code)
        }
    }

    fn parse(s: &str, keyboard_allowed: bool) -> Option<Self> {
        let (kind, number) = s.split_once(':')?;
        let code = number.parse::<u8>().ok()?;
        if number != code.to_string() {
            return None;
        }
        match (kind, code) {
            ("pad", 0 | 4..=15) => Some(Self::Pad(code)),
            ("key", 1..=12) if keyboard_allowed => Some(Self::FunctionKey(code)),
            _ => None,
        }
    }

    fn output(self) -> Output {
        let (value, label) = match self {
            Self::Pad(code) => {
                let label = if code == 0 {
                    "Отключено"
                } else {
                    INPUTS[usize::from(code)]
                };
                (format!("pad:{code}"), label.into())
            }
            Self::FunctionKey(key) => (format!("key:{key}"), format!("F{key}")),
            Self::Unknown(code) => (
                format!("unknown:{code:02x}"),
                format!("Не распознано (0x{code:02X})"),
            ),
        };
        Output { value, label }
    }
}

// Called after checking the restrictions on the standard layout.
fn keyboard_support(mapping: &[u8], has_reference: bool) -> SupportLevel {
    if has_reference {
        SupportLevel::Supported
    } else if mode(mapping) == Mode::Gamepad
        && mapping[1..=INPUTS.len()]
            .iter()
            .enumerate()
            .all(|(index, &code)| {
                matches!(Mapping::read(code, index, Mode::Gamepad), Mapping::Pad(_))
            })
    {
        SupportLevel::ExperimentalBootstrap
    } else {
        SupportLevel::Unsupported
    }
}

fn keyboard_reason(index: usize, support: SupportLevel) -> Option<&'static str> {
    if index >= 4 {
        Some(NON_PADDLE_REASON)
    } else if support == SupportLevel::Unsupported {
        Some(KEYBOARD_SOURCE_REASON)
    } else {
        None
    }
}

fn assignments(
    mapping: &[u8],
    support: SupportLevel,
    restriction: Option<&str>,
) -> Vec<Assignment> {
    let mode = mode(mapping);
    INPUTS
        .iter()
        .enumerate()
        .map(|(index, &input)| {
            let mut options = Vec::new();
            let mut reason_for_keyboard = None;
            if restriction.is_none() {
                options.extend(
                    std::iter::once(0)
                        .chain(4..=15)
                        .map(|code| Mapping::Pad(code).output()),
                );
                reason_for_keyboard = keyboard_reason(index, support);
                if reason_for_keyboard.is_none() {
                    options.extend((1..=12).map(|key| Mapping::FunctionKey(key).output()));
                }
            }
            Assignment {
                input: input.into(),
                current: Mapping::read(mapping[index + 1], index, mode).output(),
                options,
                reason: restriction.map(str::to_owned),
                keyboard_reason: reason_for_keyboard.map(str::to_owned),
            }
        })
        .collect()
}

pub fn describe(snapshot: Snapshot, active_slot: Option<u8>) -> Result<ReadResult> {
    let pages = decode_snapshot(&snapshot)?;
    let has_reference = keyboard_reference_count(&pages) != 0;
    let slots = (1..=3)
        .map(|slot| {
            let [standard, shift, _, _] = page_order(slot);
            let restriction = standard_restriction(slot, &pages);
            let keyboard_support = if restriction.is_none() {
                keyboard_support(&pages[&standard], has_reference)
            } else {
                SupportLevel::Unsupported
            };
            let shift_reason = if mode(&pages[&shift]) == Mode::Unknown {
                "Раскладка Shift использует неподтверждённый формат клавиатурных назначений"
            } else {
                "Раскладка Shift доступна только для чтения"
            };
            SlotView {
                slot,
                assignments: assignments(
                    &pages[&standard],
                    keyboard_support,
                    restriction.as_deref(),
                ),
                shift_assignments: assignments(
                    &pages[&shift],
                    SupportLevel::Unsupported,
                    Some(shift_reason),
                ),
                keyboard_support,
            }
        })
        .collect();
    Ok(ReadResult {
        snapshot,
        active_slot,
        slots,
    })
}

fn changes_and_conflicts(before: &[u8], after: &[u8]) -> (Vec<Change>, Vec<Conflict>) {
    let mut changes = Vec::new();
    let mut groups: Vec<Conflict> = Vec::new();
    let before_mode = mode(before);
    let after_mode = mode(after);
    for (index, &input) in INPUTS.iter().enumerate() {
        let old = Mapping::read(before[index + 1], index, before_mode);
        let new = Mapping::read(after[index + 1], index, after_mode);
        if old != new {
            changes.push(Change {
                input: input.into(),
                before: old.output(),
                after: new.output(),
            });
        }
        if matches!(new, Mapping::Pad(0) | Mapping::Unknown(_)) {
            continue;
        }
        let output = new.output();
        if let Some(group) = groups.iter_mut().find(|group| group.output == output) {
            group.inputs.push(input.into());
        } else {
            groups.push(Conflict {
                output,
                inputs: vec![input.into()],
            });
        }
    }
    groups.retain(|group| group.inputs.len() > 1);
    (changes, groups)
}

/// The preview and exact expected bytes for the same edit. Only slot 3 has replacement pages.
pub struct Plan {
    pub preview: Preview,
    pub expected: Snapshot,
    pages: Pages,
}

/// Only the write policy can turn a preview into a set of replacement pages.
pub struct WritePlan {
    pub preview: Preview,
    pub expected: Snapshot,
    pub pages: Pages,
}

/// Builds an offline plan from a canonical snapshot without modifying its contents.
pub fn plan(request: &EditRequest) -> Result<Plan> {
    ensure!(
        request.slot == WRITABLE_SLOT,
        "запись разрешена только в слот 3"
    );
    let original = decode_snapshot(&request.snapshot)?;
    if let Some(reason) = standard_restriction(WRITABLE_SLOT, &original) {
        bail!(reason)
    }
    ensure!(
        !request.edits.is_empty(),
        "выберите хотя бы одно новое назначение"
    );

    let order = page_order(WRITABLE_SLOT);
    let mapping_id = order[0];
    let before = &original[&mapping_id];
    let mode_before = mode(before);
    let references = keyboard_reference_count(&original);
    let mut mapping = before.clone();
    let mut keyboard = [mode_before == Mode::Keyboard; 4];
    let mut requested_keys = [None; 4];
    let mut seen = [false; INPUTS.len()];

    for edit in &request.edits {
        let index = INPUTS
            .iter()
            .position(|&input| input == edit.input)
            .filter(|&index| !seen[index])
            .with_context(|| format!("недопустимый или повторяющийся вход {:?}", edit.input))?;
        seen[index] = true;
        let selection = Mapping::parse(&edit.output, index < 4);
        match selection {
            Some(Mapping::Pad(code)) => {
                mapping[index + 1] = code;
                if index < 4 {
                    keyboard[index] = false;
                }
            }
            Some(Mapping::FunctionKey(number)) => {
                mapping[index + 1] = 0x39 + number;
                keyboard[index] = true;
                requested_keys[index] = Some(number);
            }
            _ => {
                if index >= 4 && edit.output.starts_with("key:") {
                    bail!("{}: {NON_PADDLE_REASON}", edit.input)
                }
                bail!(
                    "{}: код назначения {:?} не поддерживается",
                    edit.input,
                    edit.output
                )
            }
        }
    }
    ensure!(
        keyboard.iter().all(|&value| value == keyboard[0]),
        "выберите для всех четырёх лепестков F1–F12 либо назначения геймпада. Смешанный режим не подтверждён"
    );
    let support = if keyboard[0] {
        keyboard_support(before, references != 0)
    } else {
        SupportLevel::Supported
    };
    let write_restriction = match support {
        SupportLevel::Supported => None,
        SupportLevel::ExperimentalBootstrap => {
            ensure!(
                requested_keys.iter().all(Option::is_some) && !seen[4..].contains(&true),
                "Для предпросмотра первого F-профиля задайте F1–F12 для всех четырёх лепестков без правок обычных кнопок"
            );
            Some(BOOTSTRAP_WRITE_RESTRICTION.to_owned())
        }
        SupportLevel::Unsupported => bail!(KEYBOARD_SOURCE_REASON),
    };
    mapping[KEYBOARD_MASK_RANGE].copy_from_slice(if keyboard[0] {
        &KEYBOARD_MASK
    } else {
        &[0, 0]
    });

    let (changes, conflicts) = changes_and_conflicts(before, &mapping);
    ensure!(!changes.is_empty(), "назначения не изменились");

    let mut expected = request.snapshot.clone();
    let mut pages = Pages::new();
    let mut page_flags_changed = false;
    for (id, expected_page) in order
        .into_iter()
        .zip(&mut expected[usize::from(WRITABLE_SLOT - 1)].pages)
    {
        let mut data = if id == mapping_id {
            mapping.clone()
        } else {
            original[&id].clone()
        };
        page_flags_changed |= data[0] & 1 == 0;
        data[0] |= 1;
        expected_page.hex = hex::encode(&data);
        pages.insert(id, data);
    }
    if support == SupportLevel::ExperimentalBootstrap {
        verify_bootstrap(&original, &expected, requested_keys)?;
    }
    let preview = Preview {
        changes,
        conflicts,
        page_flags_changed,
        support,
        write_restriction,
        removes_last_keyboard_reference: references == 1
            && is_keyboard_reference(before)
            && !keyboard[0],
    };
    Ok(Plan {
        preview,
        expected,
        pages,
    })
}

fn verify_bootstrap(original: &Pages, expected: &Snapshot, keys: [Option<u8>; 4]) -> Result<()> {
    let after = decode_snapshot(expected)?;
    let order = page_order(WRITABLE_SLOT);
    let mapping_id = order[0];
    let mapping = &after[&mapping_id];
    ensure!(
        is_keyboard_reference(mapping)
            && keys.into_iter().enumerate().all(|(index, key)| {
                key.is_some_and(|key| {
                    Mapping::read(mapping[index + 1], index, Mode::Keyboard)
                        == Mapping::FunctionKey(key)
                })
            }),
        "Результат не содержит запрошенную раскладку F1–F12"
    );
    for (&id, before) in original {
        for (offset, (&old, &new)) in before.iter().zip(&after[&id]).enumerate() {
            let valid = if offset == 0 && order.contains(&id) {
                new == (old | 1)
            } else if id == mapping_id && matches!(offset, 1..=4 | 53..=54) {
                true
            } else {
                old == new
            };
            ensure!(
                valid,
                "Первый F-профиль изменил недопустимый байт {offset} страницы {id:02X}"
            );
        }
    }
    Ok(())
}

/// Recomputes the plan and requires the existing hardware policy to allow the edit.
pub fn plan_for_write(request: &EditRequest) -> Result<WritePlan> {
    let plan = plan(request)?;
    ensure!(
        plan.preview.support == SupportLevel::Supported,
        BOOTSTRAP_WRITE_RESTRICTION
    );
    Ok(WritePlan {
        preview: plan.preview,
        expected: plan.expected,
        pages: plan.pages,
    })
}

#[cfg(test)]
mod tests;
