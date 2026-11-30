//! An MTP session: transactions (a command, maybe a data phase, the response) and the
//! operations rynas uses, over any [`Transport`].

use std::io;

use super::ptp::{self, Cursor, DeviceInfo, ObjectInfo, Refused, StorageInfo, Value, op, prop, rc};
use super::usb::Transport;

pub struct Session<T: Transport> {
    t: T,
    tid: u32,
    pub info: DeviceInfo,
}

/// What a transaction brought back: the response's parameters and the data phase, if any.
pub struct Answer {
    pub params: Vec<u32>,
    pub data: Vec<u8>,
}

impl<T: Transport> Session<T> {
    /// Asks the device what it is and opens session 1 (one left open by an earlier user of
    /// the device is closed first). What an earlier broker left unread (it ended in the middle
    /// of a transaction: a restart of rynasd) is drained first.
    pub fn open(t: T) -> io::Result<Self> {
        let mut s = Self { t, tid: 0, info: DeviceInfo::default() };
        s.t.drain();
        let info = s.transact_at(0, op::GET_DEVICE_INFO, &[], None)?;
        s.info = DeviceInfo::parse(&info.data)?;
        match s.transact_at(0, op::OPEN_SESSION, &[1], None) {
            Ok(_) => {}
            Err(e) if ptp::refused(&e).is_some_and(|r| r.code == rc::SESSION_ALREADY_OPEN) => {
                let _ = s.transact_at(1, op::CLOSE_SESSION, &[], None);
                s.transact_at(0, op::OPEN_SESSION, &[1], None)?;
            }
            Err(e) => return Err(e),
        }
        s.tid = 0;
        Ok(s)
    }

    /// Closes the session (the phone shows it is no longer in use).
    pub fn close(&mut self) {
        let _ = self.transact(op::CLOSE_SESSION, &[], None);
    }

    pub fn transact(&mut self, code: u16, params: &[u32], out: Option<&[u8]>) -> io::Result<Answer> {
        self.tid = self.tid.wrapping_add(1).max(1);
        let r = self.transact_at(self.tid, code, params, out);
        if let Err(e) = &r
            && matches!(e.kind(), io::ErrorKind::TimedOut | io::ErrorKind::InvalidData)
        {
            // what is left of this transaction would be read as the answer to the next one
            self.t.drain();
        }
        r
    }

    fn transact_at(&mut self, tid: u32, code: u16, params: &[u32], out: Option<&[u8]>) -> io::Result<Answer> {
        self.t.send(&ptp::encode(ptp::TYPE_COMMAND, code, tid, params))?;
        if let Some(data) = out {
            let mut c = ptp::header(ptp::TYPE_DATA, code, tid, data.len() as u64);
            c.extend_from_slice(data);
            self.t.send(&c)?;
        }
        let mut data = Vec::new();
        // answers of an earlier transaction (one that timed out) are passed over, and while
        // the session opens (transaction 0) those of an earlier broker's session
        for _ in 0..16 {
            let c = self.t.recv()?;
            if c.transaction != tid && !(c.kind == ptp::TYPE_RESPONSE && c.transaction == 0 && tid == 0) {
                if c.transaction < tid || tid == 0 {
                    continue;
                }
                return Err(ptp::malformed("answer to a transaction not sent"));
            }
            match c.kind {
                ptp::TYPE_DATA => data = c.payload,
                ptp::TYPE_RESPONSE => {
                    if c.code != rc::OK {
                        return Err(Refused { op: code, code: c.code }.into_io());
                    }
                    return Ok(Answer { params: c.params(), data });
                }
                _ => {}
            }
        }
        Err(ptp::malformed("no response"))
    }

    pub fn storage_ids(&mut self) -> io::Result<Vec<u32>> {
        let a = self.transact(op::GET_STORAGE_IDS, &[], None)?;
        Cursor::new(&a.data).u32_array()
    }

    pub fn storage_info(&mut self, id: u32) -> io::Result<StorageInfo> {
        StorageInfo::parse(&self.transact(op::GET_STORAGE_INFO, &[id], None)?.data)
    }

    /// The handles of the objects in `parent` ([`ptp::ROOT`]: the top of the storage).
    pub fn handles(&mut self, storage: u32, parent: u32) -> io::Result<Vec<u32>> {
        let a = self.transact(op::GET_OBJECT_HANDLES, &[storage, 0, parent], None)?;
        Cursor::new(&a.data).u32_array()
    }

    pub fn object_info(&mut self, handle: u32) -> io::Result<ObjectInfo> {
        ObjectInfo::parse(&self.transact(op::GET_OBJECT_INFO, &[handle], None)?.data)
    }

    /// The real size, also over 4 GiB; `None` when the object's info says only "4 GiB or
    /// more" (0xFFFFFFFF) and the device cannot tell the rest (a PTP-only device, a camera,
    /// has no object properties): read up to 4 GiB, such a file would be cut short.
    pub fn object_size(&mut self, handle: u32, info: &ObjectInfo) -> Option<u64> {
        if info.size32 != u32::MAX {
            return Some(u64::from(info.size32));
        }
        match self.object_prop(handle, prop::OBJECT_SIZE, 0x0008) {
            Ok(Value::Int(n)) => Some(n),
            _ => None,
        }
    }

    pub fn object_prop(&mut self, handle: u32, code: u16, ty: u16) -> io::Result<Value> {
        let a = self.transact(op::GET_OBJECT_PROP_VALUE, &[handle, u32::from(code)], None)?;
        Cursor::new(&a.data).value(ty)
    }

    /// One property of every object in `parent` (depth 1), as (handle, value).
    pub fn prop_list(&mut self, parent: u32, code: u16) -> io::Result<Vec<(u32, Value)>> {
        let a = self.transact(op::GET_OBJECT_PROP_LIST, &[parent, 0, u32::from(code), 0, 1], None)?;
        let mut c = Cursor::new(&a.data);
        let n = c.u32()? as usize;
        // each element is at least handle, code and type
        if n.saturating_mul(8) > c.left() {
            return Err(ptp::malformed("property list longer than its data"));
        }
        let mut out = Vec::with_capacity(n);
        for _ in 0..n {
            let handle = c.u32()?;
            let got = c.u16()?;
            let ty = c.u16()?;
            let v = c.value(ty)?;
            if got == code {
                out.push((handle, v));
            }
        }
        Ok(out)
    }

    pub fn device_prop_text(&mut self, code: u16) -> io::Result<String> {
        let a = self.transact(op::GET_DEVICE_PROP_VALUE, &[u32::from(code)], None)?;
        Cursor::new(&a.data).string()
    }

    /// Up to `len` bytes from `offset`.
    pub fn read(&mut self, handle: u32, offset: u64, len: u32) -> io::Result<Vec<u8>> {
        let a = if self.info.supports(op::GET_PARTIAL_OBJECT_64) {
            self.transact(op::GET_PARTIAL_OBJECT_64, &[handle, offset as u32, (offset >> 32) as u32, len], None)?
        } else {
            let off = u32::try_from(offset).map_err(|_| io::Error::from_raw_os_error(libc::EFBIG))?;
            self.transact(op::GET_PARTIAL_OBJECT, &[handle, off, len], None)?
        };
        let mut data = a.data;
        data.truncate(len as usize);
        Ok(data)
    }

    /// A new, empty file or a folder in `parent` of `storage`; its handle.
    pub fn create(&mut self, storage: u32, parent: u32, name: &str, folder: bool) -> io::Result<u32> {
        let a = self.transact(op::SEND_OBJECT_INFO, &[storage, parent], Some(&ObjectInfo::encode_new(name, folder, 0)))?;
        let handle = *a.params.get(2).ok_or_else(|| ptp::malformed("no handle for the new object"))?;
        if !folder {
            // the object exists once its (empty) data phase is done
            self.transact(op::SEND_OBJECT, &[], Some(&[]))?;
        }
        Ok(handle)
    }

    pub fn delete(&mut self, handle: u32) -> io::Result<()> {
        self.transact(op::DELETE_OBJECT, &[handle, 0], None).map(drop)
    }

    pub fn rename(&mut self, handle: u32, name: &str) -> io::Result<()> {
        let mut b = Vec::new();
        ptp::put_string(&mut b, name);
        self.transact(op::SET_OBJECT_PROP_VALUE, &[handle, u32::from(prop::OBJECT_FILE_NAME)], Some(&b)).map(drop)
    }

    pub fn move_to(&mut self, handle: u32, storage: u32, parent: u32) -> io::Result<()> {
        self.transact(op::MOVE_OBJECT, &[handle, storage, parent], None).map(drop)
    }

    pub fn begin_edit(&mut self, handle: u32) -> io::Result<()> {
        self.transact(op::BEGIN_EDIT_OBJECT, &[handle], None).map(drop)
    }

    pub fn end_edit(&mut self, handle: u32) -> io::Result<()> {
        self.transact(op::END_EDIT_OBJECT, &[handle], None).map(drop)
    }

    pub fn truncate(&mut self, handle: u32, len: u64) -> io::Result<()> {
        self.transact(op::TRUNCATE_OBJECT, &[handle, len as u32, (len >> 32) as u32], None).map(drop)
    }

    pub fn write(&mut self, handle: u32, offset: u64, data: &[u8]) -> io::Result<()> {
        self.transact(op::SEND_PARTIAL_OBJECT, &[handle, offset as u32, (offset >> 32) as u32, data.len() as u32], Some(data)).map(drop)
    }
}
