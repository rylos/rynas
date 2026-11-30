//! A device as a tree of paths: the first part names a storage (the phone's memory, a memory
//! card), the rest folders and files below it. MTP knows objects by handle only, so the
//! handles a path leads to are cached ([`Device::children`]); a folder's handles are asked
//! again when the cached ones are older than [`FRESH`] (the phone may have taken a photo
//! meanwhile), the names of the handles already seen are not.
//!
//! Writing is editing in place (Android's extensions): a new file is created empty, then its
//! bytes are sent piece by piece at their offsets, so an upload in pieces (each its own
//! request) goes on where it stopped. A device without them is read-only here.

use std::collections::{HashMap, HashSet};
use std::io;
use std::time::{Duration, Instant};

use super::proto::Entry;
use super::ptp::{self, ObjectInfo, Value, prop, rc};
use super::session::Session;
use super::usb::Transport;

/// How long a folder's list of handles is taken as it is.
pub const FRESH: Duration = Duration::from_secs(2);

/// No storage to show: the phone is locked, or not set to transfer files.
pub const NO_STORAGE: i32 = libc::ENOMEDIUM;

/// The size of a file the device says only is 4 GiB or more ([`Session::object_size`]):
/// listed as 4 GiB, never read (it would be cut short there).
const SIZE_UNKNOWN: u64 = u64::MAX;

#[derive(Debug, Clone)]
struct Storage {
    id: u32,
    name: String,
    writable: bool,
}

#[derive(Debug, Clone)]
struct Obj {
    storage: u32,
    parent: u32,
    name: String,
    folder: bool,
    size: u64,
    mtime: i64,
}

/// Where a path leads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Node {
    Top,
    Storage(u32),
    Object(u32),
}

pub struct Device<T: Transport> {
    s: Session<T>,
    storages: Vec<Storage>,
    objects: HashMap<u32, Obj>,
    children: HashMap<(u32, u32), (Instant, Vec<u32>)>,
    /// files being edited (BeginEditObject sent), ended by [`Device::close`]
    edits: HashSet<u32>,
    /// the device listed a folder's properties in one request until it failed once
    prop_list: bool,
    /// turns the fields of a date without a zone into Unix seconds (local time)
    local: fn([i32; 6]) -> Option<i64>,
}

fn errno(n: i32) -> io::Error {
    io::Error::from_raw_os_error(n)
}

/// Unix seconds of a local time, the way `mktime` reads it (the zone was loaded before
/// the process lost access to the files).
pub fn mktime(f: [i32; 6]) -> Option<i64> {
    // SAFETY: a zeroed tm is valid; mktime only reads and normalizes it
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    tm.tm_year = f[0] - 1900;
    tm.tm_mon = f[1] - 1;
    tm.tm_mday = f[2];
    tm.tm_hour = f[3];
    tm.tm_min = f[4];
    tm.tm_sec = f[5];
    tm.tm_isdst = -1;
    // SAFETY: a valid tm
    let t = unsafe { libc::mktime(&mut tm) };
    (t != -1).then_some(t)
}

/// The name a storage shows under: its description, made a plain name and unique.
fn storage_name(desc: &str, label: &str, id: u32, taken: &[Storage]) -> String {
    let base = [desc, label].into_iter().map(|s| s.replace(['/', '\0'], "-").trim().to_string()).find(|s| !s.is_empty() && s != "." && s != "..").unwrap_or_else(|| format!("Storage {id:08X}"));
    let mut name = base.clone();
    let mut n = 2;
    while taken.iter().any(|s| s.name.eq_ignore_ascii_case(&name)) {
        name = format!("{base} ({n})");
        n += 1;
    }
    name
}

impl<T: Transport> Device<T> {
    pub fn new(s: Session<T>, local: fn([i32; 6]) -> Option<i64>) -> Self {
        Self { s, storages: Vec::new(), objects: HashMap::new(), children: HashMap::new(), edits: HashSet::new(), prop_list: true, local }
    }

    /// The name to show: the one the owner gave the device, else maker and model.
    pub fn display_name(&mut self) -> String {
        if self.s.info.device_props.contains(&prop::DEVICE_FRIENDLY_NAME)
            && let Ok(n) = self.s.device_prop_text(prop::DEVICE_FRIENDLY_NAME)
            && !n.trim().is_empty()
        {
            return n.trim().to_string();
        }
        let (maker, model) = (self.s.info.manufacturer.trim(), self.s.info.model.trim());
        let maker = maker.chars().next().map(|c| c.to_uppercase().collect::<String>() + &maker[c.len_utf8()..]).unwrap_or_default();
        match (maker.is_empty(), model.is_empty()) {
            (false, false) if !model.to_lowercase().starts_with(&maker.to_lowercase()) => format!("{maker} {model}"),
            (_, false) => model.to_string(),
            (false, true) => maker,
            (true, true) => "MTP".into(),
        }
    }

    pub fn writable(&self) -> bool {
        self.s.info.edits_in_place()
    }

    pub fn close_session(&mut self) {
        for h in std::mem::take(&mut self.edits) {
            let _ = self.s.end_edit(h);
        }
        self.s.close();
    }

    fn refresh_storages(&mut self) -> io::Result<()> {
        let ids = self.s.storage_ids()?;
        let mut list: Vec<Storage> = Vec::new();
        for id in ids {
            // a storage id with an empty low half is a slot with no medium (PTP)
            if id & 0xFFFF == 0 {
                continue;
            }
            let Ok(info) = self.s.storage_info(id) else { continue };
            let name = storage_name(&info.description, &info.label, id, &list);
            list.push(Storage { id, name, writable: info.writable() });
        }
        self.storages = list;
        Ok(())
    }

    fn storage_by_name(&mut self, name: &str) -> io::Result<u32> {
        let find = |l: &[Storage]| l.iter().find(|s| s.name == name).or_else(|| l.iter().find(|s| s.name.eq_ignore_ascii_case(name))).map(|s| s.id);
        if let Some(id) = find(&self.storages) {
            return Ok(id);
        }
        self.refresh_storages()?;
        if self.storages.is_empty() {
            return Err(errno(NO_STORAGE));
        }
        find(&self.storages).ok_or_else(|| errno(libc::ENOENT))
    }

    fn storage_writable(&self, id: u32) -> bool {
        self.storages.iter().find(|s| s.id == id).is_none_or(|s| s.writable)
    }

    /// Whether something can be written at `path`: the device edits in place and its storage
    /// is not read-only (never the list of storages itself).
    pub fn writable_at(&mut self, path: &[String]) -> io::Result<bool> {
        let Some(first) = path.first() else { return Ok(false) };
        if !self.writable() {
            return Ok(false);
        }
        let id = self.storage_by_name(first)?;
        Ok(self.storage_writable(id))
    }

    fn date(&self, s: &str) -> i64 {
        ptp::parse_date(s, self.local).unwrap_or(0)
    }

    fn remember(&mut self, handle: u32, info: &ObjectInfo) -> Obj {
        let size = if info.is_folder() { 0 } else { self.s.object_size(handle, info).unwrap_or(SIZE_UNKNOWN) };
        let o = Obj { storage: info.storage, parent: info.parent, name: info.name.clone(), folder: info.is_folder(), size, mtime: self.date(&info.modified) };
        self.objects.insert(handle, o.clone());
        o
    }

    fn fetch(&mut self, handle: u32) -> io::Result<Obj> {
        let info = self.s.object_info(handle)?;
        Ok(self.remember(handle, &info))
    }

    /// The handles in a folder, as fresh as [`FRESH`] (or now, `fresh`), every one known.
    fn children(&mut self, storage: u32, parent: u32, fresh: bool) -> io::Result<Vec<u32>> {
        if !fresh
            && let Some((at, list)) = self.children.get(&(storage, parent))
            && at.elapsed() < FRESH
        {
            return Ok(list.clone());
        }
        let handles = if parent == ptp::ROOT { self.top_handles(storage)? } else { self.s.handles(storage, parent)? };
        let unknown: Vec<u32> = handles.iter().copied().filter(|h| !self.objects.contains_key(h)).collect();
        if unknown.len() > 8 && parent != ptp::ROOT && self.prop_list && self.s.info.supports(ptp::op::GET_OBJECT_PROP_LIST) {
            self.learn_by_prop_list(storage, parent, &unknown);
        }
        for h in handles.iter().copied().filter(|h| !self.objects.contains_key(h)).collect::<Vec<_>>() {
            match self.fetch(h) {
                Ok(_) => {}
                // gone between the two requests
                Err(e) if ptp::refused(&e).is_some_and(|r| r.code == rc::INVALID_OBJECT_HANDLE) => {}
                Err(e) => return Err(e),
            }
        }
        let list: Vec<u32> = handles.into_iter().filter(|h| self.objects.contains_key(h)).collect();
        self.children.insert((storage, parent), (Instant::now(), list.clone()));
        Ok(list)
    }

    /// What is at the top of a storage. Devices list it for the parent 0xFFFFFFFF; one that
    /// refuses that lists every object for 0, and the top ones are those whose parent is 0.
    fn top_handles(&mut self, storage: u32) -> io::Result<Vec<u32>> {
        match self.s.handles(storage, ptp::ROOT) {
            Ok(h) => Ok(h),
            Err(e) if ptp::refused(&e).is_some_and(|r| matches!(r.code, rc::INVALID_OBJECT_HANDLE | rc::INVALID_PARENT_OBJECT | rc::INVALID_PARAMETER)) => {
                let all = self.s.handles(storage, 0)?;
                let mut top = Vec::new();
                for h in all {
                    let o = match self.objects.get(&h) {
                        Some(o) => o.clone(),
                        None => match self.fetch(h) {
                            Ok(o) => o,
                            Err(_) => continue,
                        },
                    };
                    if o.parent == 0 || o.parent == ptp::ROOT {
                        top.push(h);
                    }
                }
                Ok(top)
            }
            Err(e) => Err(e),
        }
    }

    /// Names, kinds, sizes and dates of a folder's new objects in four requests instead of
    /// one per object. Only complete answers count: an object it left out is asked for alone
    /// (the caller does), and a refusal turns this off for the session.
    fn learn_by_prop_list(&mut self, storage: u32, parent: u32, unknown: &[u32]) {
        let want: HashSet<u32> = unknown.iter().copied().collect();
        // name, format, size, date of each object
        type Props = (Option<String>, Option<u16>, Option<u64>, i64);
        let mut got: HashMap<u32, Props> = HashMap::new();
        for code in [prop::OBJECT_FILE_NAME, prop::OBJECT_FORMAT, prop::OBJECT_SIZE, prop::DATE_MODIFIED] {
            let list = match self.s.prop_list(parent, code) {
                Ok(l) => l,
                Err(e) => {
                    // the device cannot (or answered nonsense): one object at a time from now
                    // on; a connection that failed is the caller's next request to find
                    if ptp::refused(&e).is_some() || e.kind() == io::ErrorKind::InvalidData {
                        self.prop_list = false;
                    }
                    return;
                }
            };
            for (h, v) in list.into_iter().filter(|(h, _)| want.contains(h)) {
                let e = got.entry(h).or_insert((None, None, None, 0));
                match (code, v) {
                    (prop::OBJECT_FILE_NAME, Value::Text(t)) => e.0 = Some(t),
                    (prop::OBJECT_FORMAT, Value::Int(n)) => e.1 = Some(n as u16),
                    (prop::OBJECT_SIZE, Value::Int(n)) => e.2 = Some(n),
                    (prop::DATE_MODIFIED, Value::Text(t)) => e.3 = self.date(&t),
                    _ => {}
                }
            }
        }
        for (h, (name, format, size, mtime)) in got {
            if let (Some(name), Some(format), Some(size)) = (name, format, size) {
                let folder = format == ptp::FORMAT_ASSOCIATION;
                self.objects.insert(h, Obj { storage, parent, name, folder, size: if folder { 0 } else { size }, mtime });
            }
        }
    }

    /// The object called `name` in a folder: the same name first, then the same but for case
    /// (a phone's memory does not tell case apart).
    fn find_in(&mut self, storage: u32, parent: u32, name: &str, fresh: bool) -> io::Result<Option<u32>> {
        let list = self.children(storage, parent, fresh)?;
        let exact = list.iter().copied().find(|h| self.objects.get(h).is_some_and(|o| o.name == name));
        Ok(exact.or_else(|| list.iter().copied().find(|h| self.objects.get(h).is_some_and(|o| o.name.eq_ignore_ascii_case(name)))))
    }

    fn resolve(&mut self, path: &[String]) -> io::Result<Node> {
        let Some((first, rest)) = path.split_first() else { return Ok(Node::Top) };
        let storage = self.storage_by_name(first)?;
        let mut parent = ptp::ROOT;
        for (i, part) in rest.iter().enumerate() {
            let found = match self.find_in(storage, parent, part, false)? {
                Some(h) => Some(h),
                // not there a moment ago: asked again before saying so
                None => self.find_in(storage, parent, part, true)?,
            };
            let h = found.ok_or_else(|| errno(libc::ENOENT))?;
            if i + 1 < rest.len() && !self.objects.get(&h).is_some_and(|o| o.folder) {
                return Err(errno(libc::ENOTDIR));
            }
            parent = h;
        }
        Ok(if rest.is_empty() { Node::Storage(storage) } else { Node::Object(parent) })
    }

    /// The storage and the folder handle `path` names as a folder.
    fn folder(&mut self, path: &[String]) -> io::Result<(u32, u32)> {
        match self.resolve(path)? {
            Node::Top => Err(errno(libc::EPERM)),
            Node::Storage(id) => Ok((id, ptp::ROOT)),
            Node::Object(h) => {
                let o = self.objects.get(&h).cloned().ok_or_else(|| errno(libc::ENOENT))?;
                if !o.folder {
                    return Err(errno(libc::ENOTDIR));
                }
                Ok((o.storage, h))
            }
        }
    }

    fn entry(o: &Obj) -> Entry {
        let size = if o.size == SIZE_UNKNOWN { u64::from(u32::MAX) } else { o.size };
        Entry { name: o.name.clone(), dir: o.folder, size, mtime: o.mtime }
    }

    pub fn list(&mut self, path: &[String]) -> io::Result<Vec<Entry>> {
        if path.is_empty() {
            self.refresh_storages()?;
            if self.storages.is_empty() {
                return Err(errno(NO_STORAGE));
            }
            return Ok(self.storages.iter().map(|s| Entry { name: s.name.clone(), dir: true, size: 0, mtime: 0 }).collect());
        }
        let (storage, parent) = self.folder(path)?;
        let list = self.children(storage, parent, true)?;
        Ok(list.iter().filter_map(|h| self.objects.get(h)).filter(|o| super::plain_name(&o.name)).map(Self::entry).collect())
    }

    pub fn stat(&mut self, path: &[String]) -> io::Result<Entry> {
        match self.resolve(path)? {
            Node::Top => Ok(Entry { name: String::new(), dir: true, size: 0, mtime: 0 }),
            Node::Storage(id) => Ok(Entry { name: self.storages.iter().find(|s| s.id == id).map(|s| s.name.clone()).unwrap_or_default(), dir: true, size: 0, mtime: 0 }),
            Node::Object(h) => Ok(Self::entry(&self.objects[&h])),
        }
    }

    /// A file to read: its handle and how it is now.
    pub fn open(&mut self, path: &[String]) -> io::Result<(u32, Entry)> {
        let Node::Object(h) = self.resolve(path)? else { return Err(errno(libc::EISDIR)) };
        let o = self.fetch(h)?;
        if o.folder {
            return Err(errno(libc::EISDIR));
        }
        // past 4 GiB with no size known: a copy would end at 4 GiB and look complete
        if o.size == SIZE_UNKNOWN {
            return Err(errno(libc::EFBIG));
        }
        Ok((h, Self::entry(&o)))
    }

    pub fn read(&mut self, handle: u32, offset: u64, len: u32) -> io::Result<Vec<u8>> {
        self.s.read(handle, offset, len)
    }

    fn check_writable(&self, storage: u32) -> io::Result<()> {
        if !self.writable() || !self.storage_writable(storage) {
            return Err(errno(libc::EROFS));
        }
        Ok(())
    }

    fn split(path: &[String]) -> io::Result<(&[String], &str)> {
        let (name, dir) = path.split_last().ok_or_else(|| errno(libc::EPERM))?;
        if dir.is_empty() || !super::plain_name(name) {
            return Err(errno(libc::EPERM));
        }
        // a longer name would be cut on the way, and the object found under another one
        if name.encode_utf16().count() > ptp::MAX_STRING {
            return Err(errno(libc::ENAMETOOLONG));
        }
        Ok((dir, name))
    }

    fn forget(&mut self, handle: u32) {
        if let Some(o) = self.objects.remove(&handle) {
            if let Some((_, list)) = self.children.get_mut(&(o.storage, o.parent)) {
                list.retain(|h| *h != handle);
            }
            self.children.remove(&(o.storage, handle));
        }
    }

    fn adopt(&mut self, storage: u32, parent: u32, handle: u32, name: &str, folder: bool) {
        self.objects.insert(handle, Obj { storage, parent, name: name.to_string(), folder, size: 0, mtime: now() });
        if let Some((_, list)) = self.children.get_mut(&(storage, parent))
            && !list.contains(&handle)
        {
            list.push(handle);
        }
    }

    /// A new file at `path`, empty and open for writing (one there before is replaced); its
    /// handle.
    pub fn create(&mut self, path: &[String]) -> io::Result<u32> {
        let (dir, name) = Self::split(path)?;
        let (storage, parent) = self.folder(dir)?;
        self.check_writable(storage)?;
        if let Some(old) = self.find_in(storage, parent, name, true)? {
            if self.objects.get(&old).is_some_and(|o| o.folder) {
                return Err(errno(libc::EISDIR));
            }
            self.s.delete(old)?;
            self.forget(old);
        }
        let h = self.s.create(storage, parent, name, false)?;
        self.adopt(storage, parent, h, name, false);
        self.s.begin_edit(h)?;
        self.edits.insert(h);
        Ok(h)
    }

    /// An existing file open for writing from byte `at` (what is after it is cut away).
    pub fn reopen(&mut self, path: &[String], at: u64) -> io::Result<u32> {
        let Node::Object(h) = self.resolve(path)? else { return Err(errno(libc::EISDIR)) };
        let o = self.fetch(h)?;
        if o.folder {
            return Err(errno(libc::EISDIR));
        }
        self.check_writable(o.storage)?;
        if at > o.size {
            return Err(errno(libc::EINVAL));
        }
        self.s.begin_edit(h)?;
        self.edits.insert(h);
        if at < o.size {
            self.s.truncate(h, at)?;
        }
        Ok(h)
    }

    pub fn write(&mut self, handle: u32, offset: u64, data: &[u8]) -> io::Result<()> {
        if !self.edits.contains(&handle) {
            return Err(errno(libc::EBADF));
        }
        self.s.write(handle, offset, data)?;
        if let Some(o) = self.objects.get_mut(&handle) {
            o.size = o.size.max(offset + data.len() as u64);
            o.mtime = now();
        }
        Ok(())
    }

    /// Ends the writing of a file: the phone takes it in (its gallery sees it then).
    pub fn close(&mut self, handle: u32) -> io::Result<()> {
        if !self.edits.remove(&handle) {
            return Err(errno(libc::EBADF));
        }
        self.s.end_edit(handle)?;
        let _ = self.fetch(handle);
        Ok(())
    }

    pub fn mkdir(&mut self, path: &[String]) -> io::Result<()> {
        let (dir, name) = Self::split(path)?;
        let (storage, parent) = self.folder(dir)?;
        self.check_writable(storage)?;
        if self.find_in(storage, parent, name, true)?.is_some() {
            return Err(errno(libc::EEXIST));
        }
        let h = self.s.create(storage, parent, name, true)?;
        self.adopt(storage, parent, h, name, true);
        Ok(())
    }

    /// Renames or moves; never over something that is there (but the same object with
    /// another case).
    pub fn rename(&mut self, from: &[String], to: &[String]) -> io::Result<()> {
        let Node::Object(h) = self.resolve(from)? else { return Err(errno(libc::EPERM)) };
        let o = self.objects.get(&h).cloned().ok_or_else(|| errno(libc::ENOENT))?;
        let (dir, name) = Self::split(to)?;
        let (storage, parent) = self.folder(dir)?;
        self.check_writable(o.storage)?;
        if let Some(there) = self.find_in(storage, parent, name, true)?
            && there != h
        {
            return Err(errno(libc::EEXIST));
        }
        if o.folder && (parent == h || self.is_below(parent, h)) {
            return Err(errno(libc::EINVAL));
        }
        if (storage, parent) != (o.storage, o.parent) {
            self.s.move_to(h, storage, parent)?;
        }
        if name != o.name {
            self.s.rename(h, name)?;
        }
        self.forget(h);
        if let Some((_, list)) = self.children.get_mut(&(storage, parent)) {
            list.push(h);
        }
        self.objects.insert(h, Obj { storage, parent, name: name.to_string(), ..o });
        Ok(())
    }

    /// Whether folder `h` is somewhere below folder `top`.
    fn is_below(&self, mut h: u32, top: u32) -> bool {
        for _ in 0..256 {
            match self.objects.get(&h) {
                Some(o) if o.parent == top => return true,
                Some(o) if o.parent != 0 && o.parent != ptp::ROOT => h = o.parent,
                _ => return false,
            }
        }
        false
    }

    /// Removes a file, or an empty folder (the phone would delete a full one with all it
    /// holds).
    pub fn remove(&mut self, path: &[String], dir: bool) -> io::Result<()> {
        let Node::Object(h) = self.resolve(path)? else { return Err(errno(libc::EPERM)) };
        let o = self.objects.get(&h).cloned().ok_or_else(|| errno(libc::ENOENT))?;
        self.check_writable(o.storage)?;
        match (o.folder, dir) {
            (true, false) => return Err(errno(libc::EISDIR)),
            (false, true) => return Err(errno(libc::ENOTDIR)),
            (true, true) if !self.children(o.storage, h, true)?.is_empty() => return Err(errno(libc::ENOTEMPTY)),
            _ => {}
        }
        if self.edits.remove(&h) {
            let _ = self.s.end_edit(h);
        }
        self.s.delete(h)?;
        self.forget(h);
        Ok(())
    }

    /// Free and total bytes of the storage `path` is on.
    pub fn space(&mut self, path: &[String]) -> io::Result<(u64, u64)> {
        let first = path.first().ok_or_else(|| errno(libc::EPERM))?;
        let id = self.storage_by_name(first)?;
        let info = self.s.storage_info(id)?;
        Ok((info.free, info.capacity))
    }
}

fn now() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)
}
