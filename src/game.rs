//! Where the save data lives in game version 421810, and the loop that watches it.
//!
//! The game keeps all three save slots in memory, and the index of the one being played next to
//! the pointer to them. Both are read on every tick, so switching characters is picked up. If
//! another slot's playtime is the one counting up, that slot is believed over the index. A return
//! from a quest shows up as fertilizer quests going down or new items in the harvest box, and
//! that's when the plugin fertilizes and collects.
//!
//! With `HubOnly`, the game's quest manager is asked first: while its quest state says a quest is
//! set and hasn't changed since the last check, nothing else is read.
//!
//! The slot's critical section, which the game's menus take while they change the slot, is held
//! for the whole check, so the game never sees a half-moved harvest.

use crate::farm::{self, Fertilizer, Item};

/// Static pointer in `MonsterHunterWorld.exe` to the object that holds the save data pointer.
pub const SAVE_ROOT_RVA: usize = 0x501_3950;
const SAVE_PTR_OFFSET: usize = 0xA8;
/// Static pointer to the game's table of crops that can be cultivated, loaded from its data files.
/// The harvest calculation (RVA 0xF28540) looks a plot's item up in it: entry count at `+0xB8`,
/// array of entry pointers at `+0xC8`; an entry holds its category at `+0x08` and its item id at
/// `+0x10`.
pub const CROP_TABLE_RVA: usize = 0x501_2748;
const CROP_COUNT: usize = 0xB8;
const CROP_ENTRIES: usize = 0xC8;
const CROP_CATEGORY: usize = 0x08;
const CROP_ITEM: usize = 0x10;
/// More than the game has, to stop on a garbage count.
const CROP_MAX: u32 = 1000;

/// Static pointer to `sQuest`, the game's quest manager.
pub const QUEST_ROOT_RVA: usize = 0x500_ED30;
/// `sQuest`'s quest state: 0 with no quest, 1 once one is set (posted or joined), then higher as it
/// runs and ends. The game's quest setter (RVA 0x1B51210) puts it back to 0 when the quest is unset.
const QUEST_STATE: usize = 0x54;
/// Index of the slot being played, in the same object.
const SLOT_INDEX_OFFSET: usize = 0xA0;
const SLOT_SIZE: usize = 0x26_CC00;
const SLOTS: usize = 3;
// Offsets inside a slot.
const SLOT_LOCK: usize = 0x08;
const HUNTER_NAME: usize = 0x50;
const NAME_LEN: usize = 0x40;
const RESEARCH_POINTS: usize = 0x98;
const PLAYTIME: usize = 0xA0;
const ITEM_BOX: usize = 0x3_8A10;
/// The cultivation plots: item id (u32) and a second u32 per 16-byte entry, 0 for an empty plot.
/// The Botanical Research screen reads them at RVA 0x112F120.
const PLOTS: usize = 0x10_3030;
const PLOT_SLOTS: usize = 4;
const FERTILIZER: usize = 0x10_3070;
const HARVEST_BOX: usize = FERTILIZER + 0x50;
const ENTRY_SIZE: usize = 0x10;
const FERTILIZER_SLOTS: usize = 4;
const HARVEST_SLOTS: usize = 50;
const ITEM_BOX_SLOTS: usize = 200;

/// Game memory, through a trait so the logic can run against a fake in tests.
pub trait Memory {
    fn read(&self, addr: usize, buf: &mut [u8]) -> bool;
    fn write(&mut self, addr: usize, data: &[u8]) -> bool;

    fn read_u32(&self, addr: usize) -> Option<u32> {
        let mut b = [0u8; 4];
        self.read(addr, &mut b).then(|| u32::from_le_bytes(b))
    }
    fn read_u64(&self, addr: usize) -> Option<u64> {
        let mut b = [0u8; 8];
        self.read(addr, &mut b).then(|| u64::from_le_bytes(b))
    }
    fn write_u32(&mut self, addr: usize, value: u32) -> bool {
        self.write(addr, &value.to_le_bytes())
    }

    /// Enters the critical section at `addr`. Returns false, without entering, if it can't.
    fn enter(&mut self, _addr: usize) -> bool {
        true
    }
    /// Leaves the critical section `enter` entered.
    fn leave(&mut self, _addr: usize) {}
}

/// Reads `n` entries of `{ u32 id, u32 count, 8 more bytes }`.
fn read_entries(mem: &impl Memory, addr: usize, n: usize) -> Option<Vec<Item>> {
    let mut buf = vec![0u8; n * ENTRY_SIZE];
    if !mem.read(addr, &mut buf) {
        return None;
    }
    Some(
        buf.chunks_exact(ENTRY_SIZE)
            .map(|e| Item {
                id: u32::from_le_bytes(e[0..4].try_into().unwrap()),
                count: u32::from_le_bytes(e[4..8].try_into().unwrap()),
            })
            .collect(),
    )
}

/// Writes back the entries that differ from `old`, the first 8 bytes of each only.
fn write_entries(mem: &mut impl Memory, addr: usize, old: &[Item], new: &[Item]) -> bool {
    let mut ok = true;
    for (i, (_, n)) in old.iter().zip(new).enumerate().filter(|(_, (o, n))| o != n) {
        let mut b = [0u8; 8];
        b[..4].copy_from_slice(&n.id.to_le_bytes());
        b[4..].copy_from_slice(&n.count.to_le_bytes());
        ok &= mem.write(addr + i * ENTRY_SIZE, &b);
    }
    ok
}

fn to_fertilizers(entries: &[Item]) -> [Fertilizer; 4] {
    std::array::from_fn(|i| Fertilizer { kind: entries[i].id, remain: entries[i].count })
}

/// The fertilizer names in a wanted set, or "none".
fn names(wanted: &[bool; 4]) -> String {
    let list: Vec<&str> = (0..4).filter(|&i| wanted[i]).map(|i| farm::NAMES[i]).collect();
    if list.is_empty() { "none".into() } else { list.join(", ") }
}

/// Which fertilizers the crops in the slot's plots use, and the planted items as text. A crop's
/// category picks its harvest fertilizer, as in the game's harvest calculation: 1 plant, 2 bug and
/// honey, 3 fungi. Growth Up speeds every crop, so it's wanted whenever anything is planted. None
/// when the crop table can't be read.
fn crops_wanted(mem: &impl Memory, crops: usize, base: usize) -> Option<([bool; 4], Vec<String>)> {
    let table = mem.read_u64(crops)? as usize;
    if table == 0 {
        return None;
    }
    let count = mem.read_u32(table + CROP_COUNT)?;
    let entries = mem.read_u64(table + CROP_ENTRIES)? as usize;
    if count == 0 || count > CROP_MAX || entries == 0 {
        return None;
    }
    let mut category = std::collections::HashMap::new();
    for i in 0..count as usize {
        let entry = mem.read_u64(entries + i * 8)? as usize;
        if entry != 0 {
            category.insert(mem.read_u32(entry + CROP_ITEM)?, mem.read_u32(entry + CROP_CATEGORY)?);
        }
    }
    let mut wanted = [false; 4];
    let mut planted = Vec::new();
    for p in 0..PLOT_SLOTS {
        let item = mem.read_u32(base + PLOTS + p * ENTRY_SIZE)?;
        if item == 0 {
            continue;
        }
        wanted[3] = true;
        let kind = match category.get(&item) {
            Some(1) => Some(0),
            Some(3) => Some(1),
            Some(2) => Some(2),
            _ => None,
        };
        match kind {
            Some(k) => {
                wanted[k] = true;
                planted.push(format!("item {item} ({})", farm::NAMES[k]));
            }
            None => planted.push(format!("item {item} (unknown category {:?})", category.get(&item))),
        }
    }
    Some((wanted, planted))
}

fn fertilizer_list(slots: &[Fertilizer; 4]) -> String {
    let list: Vec<String> =
        slots.iter().filter(|s| s.remain > 0).map(|s| format!("type {} x{}", s.kind, s.remain)).collect();
    if list.is_empty() { "none".into() } else { list.join(", ") }
}

/// Where the game's static pointers are.
#[derive(Clone, Copy)]
pub struct Roots {
    /// The pointer to the object that holds the save data.
    pub save: usize,
    /// The pointer to `sQuest`, or `None` to check during quests too.
    pub quest: Option<usize>,
}

#[derive(Clone, Copy)]
pub struct Settings {
    pub event: bool,
    /// Whether to buy the fertilizers a hunter doesn't have.
    pub add_missing: bool,
    /// Which of `farm::KINDS` to buy and refill.
    pub wanted: [bool; 4],
    /// The pointer to the crop table, to also buy the fertilizers the crops being grown use, or
    /// `None` to go by `wanted` alone.
    pub crops: Option<usize>,
    /// The most seconds a slot's playtime can go up between two checks and count as being played.
    /// A save being loaded makes it jump by far more.
    pub max_step: u32,
}

/// What to do on a tick besides watching.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Command {
    Harvest,
    Fertilize,
    Remain,
}

#[derive(Default)]
pub struct Tracker {
    save: usize,
    slot: Option<usize>,
    /// The hunter's name in that slot. A change means another hunter was loaded into it.
    name: Vec<u8>,
    playtime: [Option<u32>; SLOTS],
    /// Set once another slot's playtime counted up while the game's index pointed elsewhere.
    index_untrusted: bool,
    /// The quest state at the last check, if it could be read.
    quest_state: Option<u32>,
    fertilizer_total: Option<u32>,
    harvest_total: Option<u32>,
    /// What the crops asked for at the last fertilizing, to log changes.
    crops_wanted: Option<[bool; 4]>,
}

impl Tracker {
    pub fn slot(&self) -> Option<usize> {
        self.slot
    }

    fn slot_base(&self) -> Option<usize> {
        self.slot.map(|s| self.save + s * SLOT_SIZE)
    }

    fn reset(&mut self) {
        *self = Self { quest_state: self.quest_state, ..Self::default() };
    }

    /// Whether a quest is set and nothing about that changed since the last check. A change of
    /// state always gets one check, so a state this plugin doesn't know can't stop it for good.
    fn on_quest(&mut self, mem: &impl Memory, quest_root: usize, log: &mut impl FnMut(String)) -> bool {
        let state = mem
            .read_u64(quest_root)
            .filter(|&p| p != 0)
            .and_then(|p| mem.read_u32(p as usize + QUEST_STATE));
        let before = std::mem::replace(&mut self.quest_state, state);
        let busy = |s: Option<u32>| s.is_some_and(|s| s != 0);
        if busy(state) && !busy(before) {
            log("a quest is set, waiting for it to end".into());
        } else if !busy(state) && busy(before) {
            log("no quest any more, checking again".into());
        }
        busy(state) && state == before
    }

    /// Finds the save data and the slot being played. Returns false while there is none, and on
    /// the check that first sees a hunter, so nothing is done to a slot that's still being loaded.
    fn locate(&mut self, mem: &impl Memory, root: usize, settings: Settings, log: &mut impl FnMut(String)) -> bool {
        let holder = mem.read_u64(root).filter(|&p| p != 0).map_or(0, |p| p as usize);
        let save = if holder == 0 {
            0
        } else {
            mem.read_u64(holder + SAVE_PTR_OFFSET).map_or(0, |p| p as usize)
        };
        if save == 0 {
            if self.save != 0 {
                log("save data unloaded".into());
            }
            self.reset();
            return false;
        }
        if save != self.save {
            if self.save != 0 {
                log("save data moved, looking for the active slot again".into());
            }
            self.reset();
            self.save = save;
        }

        let mut counting = Vec::new();
        for i in 0..SLOTS {
            let now = mem.read_u32(save + i * SLOT_SIZE + PLAYTIME);
            if let (Some(before), Some(now)) = (self.playtime[i], now)
                && now > before
                && now - before <= settings.max_step
            {
                counting.push(i);
            }
            self.playtime[i] = now;
        }
        let index = mem
            .read_u32(holder + SLOT_INDEX_OFFSET)
            .map(|i| i as usize)
            .filter(|&i| i < SLOTS && !self.index_untrusted);
        let slot = if !counting.is_empty() && !index.is_some_and(|i| counting.contains(&i)) {
            if index.is_some() {
                self.index_untrusted = true;
                log("the game's slot index doesn't follow the slot being played, going by playtime".into());
            }
            self.slot.filter(|s| counting.contains(s)).or(counting.first().copied())
        } else {
            index.or(self.slot)
        };
        let Some(slot) = slot else { return false };

        let mut name = vec![0u8; NAME_LEN];
        if !mem.read(save + slot * SLOT_SIZE + HUNTER_NAME, &mut name) {
            name.clear();
        }
        name.truncate(name.iter().position(|&b| b == 0).unwrap_or(name.len()));
        if name.is_empty() {
            // No hunter in the slot.
            self.slot = None;
            self.name.clear();
            return false;
        }
        if self.slot != Some(slot) || self.name != name {
            log(format!("playing save slot {} ({})", slot + 1, String::from_utf8_lossy(&name)));
            self.slot = Some(slot);
            self.name = name;
            self.fertilizer_total = None;
            self.harvest_total = None;
            return false;
        }
        true
    }

    /// One check. Fertilizes and collects after a quest, or when `command` asks for it.
    pub fn tick(
        &mut self,
        mem: &mut impl Memory,
        roots: Roots,
        settings: Settings,
        command: Option<Command>,
        log: &mut impl FnMut(String),
    ) {
        if let Some(quest_root) = roots.quest
            && self.on_quest(mem, quest_root, log)
            && command.is_none()
        {
            return;
        }
        if !self.locate(mem, roots.save, settings, log) {
            if command.is_some() {
                log("no save slot is being played yet, try again in a moment".into());
            }
            return;
        }
        let base = self.slot_base().unwrap();
        if !mem.enter(base + SLOT_LOCK) {
            log("error: can't lock the save slot".into());
            return;
        }
        // The lock must be let go even if something below panics, or the game would hang on it.
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.check(mem, base, settings, command, log);
        }));
        mem.leave(base + SLOT_LOCK);
        if let Err(panic) = result {
            std::panic::resume_unwind(panic);
        }
    }

    /// The check itself, with the slot locked.
    fn check(
        &mut self,
        mem: &mut impl Memory,
        base: usize,
        settings: Settings,
        command: Option<Command>,
        log: &mut impl FnMut(String),
    ) {
        let Some(ferts) = read_entries(mem, base + FERTILIZER, FERTILIZER_SLOTS) else {
            log("error: can't read the fertilizer slots".into());
            return;
        };
        let Some(harvest) = read_entries(mem, base + HARVEST_BOX, HARVEST_SLOTS) else {
            log("error: can't read the harvest box".into());
            return;
        };
        let fert_total: u32 = ferts.iter().map(|f| f.count).sum();
        let harvest_total: u32 = harvest.iter().filter(|h| h.id != 0).map(|h| h.count).sum();

        let first = self.fertilizer_total.is_none();
        let quest = self.fertilizer_total.is_some_and(|t| fert_total < t);
        let new_items = self.harvest_total.is_some_and(|t| harvest_total > t);

        if command == Some(Command::Remain) {
            log(format!("fertilizer: {}", fertilizer_list(&to_fertilizers(&ferts))));
        }
        if quest || first || command == Some(Command::Fertilize) {
            self.fertilize(mem, base, &ferts, settings, command == Some(Command::Fertilize), log);
        }
        if quest || first || new_items || command == Some(Command::Harvest) || command == Some(Command::Fertilize) {
            self.collect(mem, base, harvest_total, log);
        }

        // What it is now, after any change above, so the plugin's own writes don't count as a quest.
        self.fertilizer_total = read_entries(mem, base + FERTILIZER, FERTILIZER_SLOTS)
            .map(|f| f.iter().map(|f| f.count).sum());
        self.harvest_total = read_entries(mem, base + HARVEST_BOX, HARVEST_SLOTS)
            .map(|h| h.iter().filter(|h| h.id != 0).map(|h| h.count).sum());
    }

    fn fertilize(
        &mut self,
        mem: &mut impl Memory,
        base: usize,
        entries: &[Item],
        settings: Settings,
        force: bool,
        log: &mut impl FnMut(String),
    ) {
        let Some(points) = mem.read_u32(base + RESEARCH_POINTS) else {
            log("error: can't read the research points".into());
            return;
        };
        let current = to_fertilizers(entries);
        let mut wanted = settings.wanted;
        if let Some(crops) = settings.crops {
            let found = crops_wanted(mem, crops, base);
            let by_crops = found.as_ref().map_or([true; 4], |(w, _)| *w);
            if self.crops_wanted != Some(by_crops) {
                match &found {
                    Some((w, planted)) => log(format!(
                        "crops: {}, so fertilizers used: {}",
                        if planted.is_empty() { "nothing planted".to_owned() } else { planted.join(", ") },
                        names(w)
                    )),
                    None => log("crops: can't read the crop table, so all four fertilizers are used".into()),
                }
                self.crops_wanted = Some(by_crops);
            }
            for (w, c) in wanted.iter_mut().zip(by_crops) {
                *w |= c;
            }
        }
        let Some(plan) = farm::plan_fertilize(current, points, settings.event, settings.add_missing, wanted, force) else {
            if force {
                log(format!("fertilizer already full: {}", fertilizer_list(&current)));
            }
            return;
        };
        if plan.cost > 0 {
            let new: Vec<Item> = plan.slots.iter().map(|f| Item { id: f.kind, count: f.remain }).collect();
            if !mem.write_u32(base + RESEARCH_POINTS, points - plan.cost)
                || !write_entries(mem, base + FERTILIZER, entries, &new)
            {
                log("error: can't write the fertilizer slots".into());
                return;
            }
            let mut what = Vec::new();
            if !plan.added.is_empty() {
                what.push(format!("added type {:?}", plan.added));
            }
            if plan.refilled {
                what.push("refilled".into());
            }
            log(format!(
                "fertilizer {} for {} research points ({} left): {}",
                what.join(" and "),
                plan.cost,
                points - plan.cost,
                fertilizer_list(&plan.slots)
            ));
        }
        if let Some(need) = plan.short_of {
            log(format!("not enough research points to fertilize: have {}, need {need}", points - plan.cost));
        }
    }

    fn collect(&self, mem: &mut impl Memory, base: usize, harvest_total: u32, log: &mut impl FnMut(String)) {
        if harvest_total == 0 {
            return;
        }
        let (Some(old_harvest), Some(old_items)) = (
            read_entries(mem, base + HARVEST_BOX, HARVEST_SLOTS),
            read_entries(mem, base + ITEM_BOX, ITEM_BOX_SLOTS),
        ) else {
            log("error: can't read the harvest box or item box".into());
            return;
        };
        let (mut harvest, mut items) = (old_harvest.clone(), old_items.clone());
        let got = farm::collect(&mut harvest, &mut items);
        if got.moved == 0 {
            log(format!("harvest box: {} items don't fit in the item box", got.left));
            return;
        }
        // Item box first: if writing the harvest box fails, items are doubled rather than lost.
        if !write_entries(mem, base + ITEM_BOX, &old_items, &items)
            || !write_entries(mem, base + HARVEST_BOX, &old_harvest, &harvest)
        {
            log("error: can't write the item box or harvest box".into());
            return;
        }
        if got.left > 0 {
            log(format!("collected {} items, {} don't fit in the item box and stay in the harvest box", got.moved, got.left));
        } else {
            log(format!("collected {} items", got.moved));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    const ROOT: usize = 0x1000;
    const HOLDER: usize = 0x2000;
    const SAVE: usize = 0x10_0000;
    const QUEST_ROOT: usize = 0x3000;
    const QUEST: usize = 0x4000;

    /// Sparse little-endian memory. Unwritten bytes read as zero inside the save, and fail outside.
    #[derive(Default)]
    struct Fake(HashMap<usize, u8>);

    impl Memory for Fake {
        fn read(&self, addr: usize, buf: &mut [u8]) -> bool {
            for (i, b) in buf.iter_mut().enumerate() {
                *b = *self.0.get(&(addr + i)).unwrap_or(&0);
            }
            addr >= ROOT
        }
        fn write(&mut self, addr: usize, data: &[u8]) -> bool {
            for (i, b) in data.iter().enumerate() {
                self.0.insert(addr + i, *b);
            }
            true
        }
    }

    impl Fake {
        fn new() -> Self {
            let mut m = Self::default();
            m.write(ROOT, &(HOLDER as u64).to_le_bytes());
            m.write(HOLDER + SAVE_PTR_OFFSET, &(SAVE as u64).to_le_bytes());
            m.write(QUEST_ROOT, &(QUEST as u64).to_le_bytes());
            for s in 0..SLOTS {
                m.write(Self::slot(s) + HUNTER_NAME, format!("Hunter{s}").as_bytes());
            }
            m
        }
        fn set_quest_state(&mut self, state: u32) {
            self.write_u32(QUEST + QUEST_STATE, state);
        }
        /// The game's index of the slot being played.
        fn set_index(&mut self, s: usize) {
            self.write_u32(HOLDER + SLOT_INDEX_OFFSET, s as u32);
        }
        fn slot(s: usize) -> usize {
            SAVE + s * SLOT_SIZE
        }
        fn set(&mut self, addr: usize, id: u32, count: u32) {
            self.write_u32(addr, id);
            self.write_u32(addr + 4, count);
        }
        fn get(&self, addr: usize) -> (u32, u32) {
            (self.read_u32(addr).unwrap(), self.read_u32(addr + 4).unwrap())
        }
        fn tick_playtime(&mut self, s: usize) {
            let a = Self::slot(s) + PLAYTIME;
            let t = self.read_u32(a).unwrap();
            self.write_u32(a, t + 5);
        }
        fn set_ferts(&mut self, s: usize, r: [u32; 4]) {
            for i in 0..4 {
                self.set(Self::slot(s) + FERTILIZER + i * ENTRY_SIZE, farm::KINDS[i], r[i]);
            }
        }
        fn ferts(&self, s: usize) -> [u32; 4] {
            std::array::from_fn(|i| self.get(Self::slot(s) + FERTILIZER + i * ENTRY_SIZE).1)
        }
        /// What the game does on a return from a quest.
        fn quest(&mut self, s: usize, harvest: &[(u32, u32)]) {
            let r = self.ferts(s);
            self.set_ferts(s, r.map(|x| x.saturating_sub(1)));
            for (i, &(id, n)) in harvest.iter().enumerate() {
                let a = Self::slot(s) + HARVEST_BOX + i * ENTRY_SIZE;
                let (_, have) = self.get(a);
                self.set(a, id, have + n);
            }
        }
    }

    fn tick(t: &mut Tracker, m: &mut Fake, cmd: Option<Command>) -> Vec<String> {
        tick_with(t, m, cmd, [true; 4], None)
    }

    fn tick_with(t: &mut Tracker, m: &mut Fake, cmd: Option<Command>, wanted: [bool; 4], crops: Option<usize>) -> Vec<String> {
        let mut lines = Vec::new();
        let settings = Settings { event: false, add_missing: true, wanted, crops, max_step: 20 };
        let roots = Roots { save: ROOT, quest: Some(QUEST_ROOT) };
        t.tick(m, roots, settings, cmd, &mut |l| lines.push(l));
        lines
    }

    const CROPS_ROOT: usize = 0x5000;
    const CROPS: usize = 0x6000;
    const CROP_ARRAY: usize = 0x7000;

    impl Fake {
        /// A crop table of (item, category) and the plots of slot `s`.
        fn set_crops(&mut self, table: &[(u32, u32)], s: usize, plots: &[u32]) {
            self.write(CROPS_ROOT, &(CROPS as u64).to_le_bytes());
            self.write_u32(CROPS + CROP_COUNT, table.len() as u32);
            self.write(CROPS + CROP_ENTRIES, &(CROP_ARRAY as u64).to_le_bytes());
            for (i, &(item, cat)) in table.iter().enumerate() {
                let entry = 0x8000 + i * 0x40;
                self.write(CROP_ARRAY + i * 8, &(entry as u64).to_le_bytes());
                self.write_u32(entry + CROP_ITEM, item);
                self.write_u32(entry + CROP_CATEGORY, cat);
            }
            for (p, &item) in plots.iter().enumerate() {
                self.write_u32(Self::slot(s) + PLOTS + p * ENTRY_SIZE, item);
            }
        }
    }

    #[test]
    fn buys_only_what_the_crops_use() {
        let mut m = Fake::new();
        m.set_ferts(1, [0, 0, 0, 0]);
        m.write_u32(Fake::slot(1) + RESEARCH_POINTS, 10_000);
        m.set_crops(&[(10, 1), (20, 2), (30, 3)], 1, &[10, 0, 10]);
        m.set_index(1);
        let mut t = Tracker::default();
        tick_with(&mut t, &mut m, None, [false; 4], Some(CROPS_ROOT));
        m.tick_playtime(1);
        let lines = tick_with(&mut t, &mut m, None, [false; 4], Some(CROPS_ROOT));
        assert!(lines.iter().any(|l| l.contains("fertilizers used: Plant, Growth")), "{lines:?}");
        let kinds: Vec<u32> = (0..4).map(|i| m.get(Fake::slot(1) + FERTILIZER + i * ENTRY_SIZE).0).collect();
        assert_eq!(kinds, vec![2, 8, 0, 0]);
        assert_eq!(m.read_u32(Fake::slot(1) + RESEARCH_POINTS), Some(10_000 - 250 - 500 - 600));
    }

    #[test]
    fn crop_categories_pick_the_harvest_fertilizer() {
        let mut m = Fake::new();
        m.set_crops(&[(10, 1), (20, 2), (30, 3)], 0, &[20, 30]);
        let (w, _) = crops_wanted(&m, CROPS_ROOT, Fake::slot(0)).unwrap();
        assert_eq!(w, [false, true, true, true]);
        m.set_crops(&[(10, 1)], 0, &[0, 0, 0, 0]);
        assert_eq!(crops_wanted(&m, CROPS_ROOT, Fake::slot(0)).unwrap().0, [false; 4]);
        // No table yet: unknown.
        let m = Fake::new();
        assert!(crops_wanted(&m, CROPS_ROOT, Fake::slot(0)).is_none());
    }

    #[test]
    fn collects_after_every_quest_and_refills_when_low() {
        let mut m = Fake::new();
        m.set_ferts(1, [9, 9, 9, 9]);
        m.write_u32(Fake::slot(1) + RESEARCH_POINTS, 5000);
        m.set(Fake::slot(1) + ITEM_BOX, 100, 10);
        m.set_index(1);
        let mut t = Tracker::default();

        tick(&mut t, &mut m, None);
        assert_eq!(t.slot(), Some(1));
        assert_eq!(m.get(Fake::slot(1) + ITEM_BOX), (100, 10), "nothing is done on the check that finds the slot");

        for quest in 1..=10 {
            m.tick_playtime(1);
            m.quest(1, &[(100, 2), (200, 3)]);
            tick(&mut t, &mut m, None);
            m.tick_playtime(1);
            tick(&mut t, &mut m, None);
            assert_eq!(m.get(Fake::slot(1) + HARVEST_BOX), (0, 0), "quest {quest}: harvest box emptied");
            assert_eq!(m.get(Fake::slot(1) + ITEM_BOX), (100, 10 + 2 * quest));
            assert_eq!(m.get(Fake::slot(1) + ITEM_BOX + ENTRY_SIZE), (200, 3 * quest));
            assert!(m.ferts(1).iter().all(|&r| r >= farm::REFILL_BELOW), "quest {quest}: {:?}", m.ferts(1));
        }
        // 9 -> 4 on quest 5 and again on quest 10.
        assert_eq!(m.read_u32(Fake::slot(1) + RESEARCH_POINTS), Some(5000 - 2 * 600));
    }

    #[test]
    fn follows_a_character_switch() {
        let mut m = Fake::new();
        m.set_ferts(0, [9, 9, 9, 9]);
        m.set_ferts(2, [9, 9, 9, 9]);
        let mut t = Tracker::default();
        tick(&mut t, &mut m, None);
        m.tick_playtime(0);
        tick(&mut t, &mut m, None);
        assert_eq!(t.slot(), Some(0));

        // Back to the title, slot 3 loaded: only its playtime moves now.
        m.set_index(2);
        m.tick_playtime(2);
        tick(&mut t, &mut m, None);
        assert_eq!(t.slot(), Some(2));
        m.tick_playtime(2);
        m.quest(2, &[(300, 1)]);
        tick(&mut t, &mut m, None);
        assert_eq!(m.get(Fake::slot(2) + ITEM_BOX), (300, 1));
    }

    #[test]
    fn waits_for_save_data() {
        let mut m = Fake::new();
        m.write(HOLDER + SAVE_PTR_OFFSET, &0u64.to_le_bytes());
        let mut t = Tracker::default();
        tick(&mut t, &mut m, None);
        m.tick_playtime(0);
        let lines = tick(&mut t, &mut m, Some(Command::Harvest));
        assert_eq!(t.slot(), None);
        assert_eq!(lines, vec!["no save slot is being played yet, try again in a moment".to_string()]);
    }

    #[test]
    fn a_save_being_loaded_is_not_a_slot_being_played() {
        let mut m = Fake::new();
        m.set_ferts(0, [9, 9, 9, 9]);
        let mut t = Tracker::default();
        tick(&mut t, &mut m, None);
        // Slot 2's playtime jumps from nothing to hours when the save is read.
        m.write_u32(Fake::slot(1) + PLAYTIME, 400_000);
        m.tick_playtime(0);
        tick(&mut t, &mut m, None);
        assert_eq!(t.slot(), Some(0));
    }

    #[test]
    fn goes_by_playtime_when_the_index_does_not_follow() {
        let mut m = Fake::new();
        m.set_ferts(2, [9, 9, 9, 9]);
        let mut t = Tracker::default();
        tick(&mut t, &mut m, None);
        assert_eq!(t.slot(), Some(0));
        m.tick_playtime(2);
        tick(&mut t, &mut m, None);
        assert_eq!(t.slot(), Some(2));
        // Paused: no playtime moves, and the index still says slot 1.
        tick(&mut t, &mut m, None);
        assert_eq!(t.slot(), Some(2));
        m.tick_playtime(2);
        m.quest(2, &[(300, 4)]);
        tick(&mut t, &mut m, None);
        assert_eq!(m.get(Fake::slot(2) + ITEM_BOX), (300, 4));
    }

    #[test]
    fn another_hunter_in_the_slot_starts_over() {
        let mut m = Fake::new();
        m.set_ferts(0, [9, 9, 9, 9]);
        let mut t = Tracker::default();
        tick(&mut t, &mut m, None);
        tick(&mut t, &mut m, None);
        // The save is loaded over the placeholder: lower fertilizer, but no quest was done.
        m.write(Fake::slot(0) + HUNTER_NAME, b"Loaded\0");
        m.set_ferts(0, [6, 6, 6, 6]);
        m.write_u32(Fake::slot(0) + RESEARCH_POINTS, 5000);
        let lines = tick(&mut t, &mut m, None);
        assert_eq!(lines, vec!["playing save slot 1 (Loaded)".to_string()]);
        tick(&mut t, &mut m, None);
        assert_eq!(m.ferts(0), [6, 6, 6, 6]);
        assert_eq!(m.read_u32(Fake::slot(0) + RESEARCH_POINTS), Some(5000));
    }

    #[test]
    fn an_empty_slot_is_left_alone() {
        let mut m = Fake::new();
        m.write(Fake::slot(0) + HUNTER_NAME, &[0; 8]);
        m.write_u32(Fake::slot(0) + RESEARCH_POINTS, 5000);
        let mut t = Tracker::default();
        tick(&mut t, &mut m, None);
        tick(&mut t, &mut m, None);
        assert_eq!(t.slot(), None);
        assert_eq!(m.read_u32(Fake::slot(0) + RESEARCH_POINTS), Some(5000));
    }

    #[test]
    fn waits_while_a_quest_is_set() {
        let mut m = Fake::new();
        m.set_ferts(0, [9, 9, 9, 9]);
        let mut t = Tracker::default();
        tick(&mut t, &mut m, None);
        tick(&mut t, &mut m, None);

        // Posted in the hub: one check for the change, then nothing.
        m.set_quest_state(1);
        let lines = tick(&mut t, &mut m, None);
        assert_eq!(lines, vec!["a quest is set, waiting for it to end".to_string()]);
        m.set(Fake::slot(0) + HARVEST_BOX, 300, 2);
        assert!(tick(&mut t, &mut m, None).is_empty());
        assert_eq!(m.get(Fake::slot(0) + HARVEST_BOX), (300, 2), "left alone during the quest");
        // A command is still answered, with a full check.
        let lines = tick(&mut t, &mut m, Some(Command::Remain));
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert_eq!(m.get(Fake::slot(0) + ITEM_BOX), (300, 2));

        // The quest runs and ends; its state moving on gets a check each time.
        m.set_quest_state(2);
        m.quest(0, &[(300, 3)]);
        tick(&mut t, &mut m, None);
        assert_eq!(m.get(Fake::slot(0) + ITEM_BOX), (300, 5));

        // Back in the hub.
        m.set_quest_state(0);
        m.set(Fake::slot(0) + HARVEST_BOX, 300, 1);
        let lines = tick(&mut t, &mut m, None);
        assert_eq!(lines, vec!["no quest any more, checking again".to_string(), "collected 1 items".to_string()]);
    }

    #[test]
    fn an_unreadable_quest_state_does_not_stop_the_checks() {
        let mut m = Fake::new();
        m.write(QUEST_ROOT, &0u64.to_le_bytes());
        m.set_ferts(0, [9, 9, 9, 9]);
        let mut t = Tracker::default();
        tick(&mut t, &mut m, None);
        tick(&mut t, &mut m, None);
        m.quest(0, &[(300, 3)]);
        tick(&mut t, &mut m, None);
        assert_eq!(m.get(Fake::slot(0) + ITEM_BOX), (300, 3));
    }

    #[test]
    fn no_points_no_change() {
        let mut m = Fake::new();
        m.set_ferts(0, [4, 4, 4, 4]);
        m.write_u32(Fake::slot(0) + RESEARCH_POINTS, 100);
        let mut t = Tracker::default();
        tick(&mut t, &mut m, None);
        m.tick_playtime(0);
        let lines = tick(&mut t, &mut m, None);
        assert_eq!(m.ferts(0), [4, 4, 4, 4]);
        assert_eq!(m.read_u32(Fake::slot(0) + RESEARCH_POINTS), Some(100));
        assert!(lines.iter().any(|l| l.contains("not enough research points")), "{lines:?}");
    }
}
