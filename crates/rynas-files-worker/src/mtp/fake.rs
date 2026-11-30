//! A phone in memory that answers MTP the way Android's server does (the parts rynas uses),
//! for the tests: a [`Transport`] that executes each command it is sent.

use std::collections::{BTreeMap, HashSet, VecDeque};
use std::io;
use std::sync::{Arc, Mutex};

use super::ptp::{self, Container, Cursor, HEADER, ObjectInfo, op, prop, rc};
use super::usb::Transport;

#[derive(Debug, Clone)]
pub struct Obj {
    pub storage: u32,
    /// 0 at the top of a storage (as Android says)
    pub parent: u32,
    pub name: String,
    pub folder: bool,
    pub data: Vec<u8>,
    /// a size to report instead of the data's (a file over 4 GiB without the bytes)
    pub fake_size: Option<u64>,
}

#[derive(Debug, Default)]
pub struct State {
    pub storages: Vec<(u32, String)>,
    pub objects: BTreeMap<u32, Obj>,
    pub next: u32,
    pub edits: HashSet<u32>,
    /// shows no storage (a locked phone)
    pub locked: bool,
    /// refuses GetObjectHandles for the parent 0xFFFFFFFF (some devices)
    pub refuse_root: bool,
    /// answers GetObjectPropList
    pub prop_list: bool,
    /// has Android's editing extensions
    pub edits_ext: bool,
    /// refuses GetObjectPropValue (a PTP-only device: a camera, an iPhone)
    pub no_props: bool,
    /// a drain finds nothing (what an earlier session left comes only after it)
    pub no_drain: bool,
    pub friendly: String,
    /// every operation received, in order
    pub ops: Vec<u16>,
    pub open_session: bool,
}

impl State {
    pub fn android() -> Self {
        Self { storages: vec![(0x0001_0001, "Internal storage".into())], next: 100, prop_list: true, edits_ext: true, friendly: "Pixel di prova".into(), ..Default::default() }
    }

    pub fn add(&mut self, parent: u32, name: &str, folder: bool, data: &[u8]) -> u32 {
        let h = self.next;
        self.next += 1;
        let storage = self.storages[0].0;
        self.objects.insert(h, Obj { storage, parent, name: name.into(), folder, data: data.to_vec(), fake_size: None });
        h
    }

    fn size(o: &Obj) -> u64 {
        o.fake_size.unwrap_or(o.data.len() as u64)
    }

    fn remove_tree(&mut self, h: u32) {
        let kids: Vec<u32> = self.objects.iter().filter(|(_, o)| o.parent == h).map(|(k, _)| *k).collect();
        for k in kids {
            self.remove_tree(k);
        }
        self.objects.remove(&h);
    }
}

/// A command waiting for its data phase: operation, transaction, parameters.
type Pending = (u16, u32, Vec<u32>);

#[derive(Clone)]
pub struct Fake {
    pub state: Arc<Mutex<State>>,
    queue: Arc<Mutex<VecDeque<Container>>>,
    pending: Arc<Mutex<Option<Pending>>>,
    /// the handle the next SendObject fills
    send_target: Arc<Mutex<Option<u32>>>,
}

impl Fake {
    pub fn new(state: State) -> Self {
        Self { state: Arc::new(Mutex::new(state)), queue: Default::default(), pending: Default::default(), send_target: Default::default() }
    }

    /// A container the device still has to send from an earlier transaction (a broker that
    /// ended in the middle of it).
    pub fn leave(&self, c: Container) {
        self.queue.lock().unwrap().push_back(c);
    }

    fn reply(&self, code: u16, tid: u32, data: Option<Vec<u8>>, rcode: u16, params: &[u32]) {
        let mut q = self.queue.lock().unwrap();
        if let Some(d) = data {
            q.push_back(Container { kind: ptp::TYPE_DATA, code, transaction: tid, payload: d });
        }
        let mut payload = Vec::new();
        for p in params {
            payload.extend_from_slice(&p.to_le_bytes());
        }
        q.push_back(Container { kind: ptp::TYPE_RESPONSE, code: rcode, transaction: tid, payload });
    }

    fn device_info(st: &State) -> Vec<u8> {
        let mut ops = vec![
            op::GET_DEVICE_INFO,
            op::OPEN_SESSION,
            op::CLOSE_SESSION,
            op::GET_STORAGE_IDS,
            op::GET_STORAGE_INFO,
            op::GET_OBJECT_HANDLES,
            op::GET_OBJECT_INFO,
            op::DELETE_OBJECT,
            op::SEND_OBJECT_INFO,
            op::SEND_OBJECT,
            op::MOVE_OBJECT,
            op::GET_PARTIAL_OBJECT,
            op::GET_OBJECT_PROP_VALUE,
            op::SET_OBJECT_PROP_VALUE,
            op::GET_DEVICE_PROP_VALUE,
            op::GET_PARTIAL_OBJECT_64,
        ];
        if st.prop_list {
            ops.push(op::GET_OBJECT_PROP_LIST);
        }
        if st.edits_ext {
            ops.extend([op::SEND_PARTIAL_OBJECT, op::TRUNCATE_OBJECT, op::BEGIN_EDIT_OBJECT, op::END_EDIT_OBJECT]);
        }
        let mut b = Vec::new();
        b.extend_from_slice(&100u16.to_le_bytes());
        b.extend_from_slice(&6u32.to_le_bytes());
        b.extend_from_slice(&100u16.to_le_bytes());
        ptp::put_string(&mut b, "microsoft.com: 1.0; android.com: 1.0;");
        b.extend_from_slice(&0u16.to_le_bytes());
        let arr16 = |b: &mut Vec<u8>, v: &[u16]| {
            b.extend_from_slice(&(v.len() as u32).to_le_bytes());
            for x in v {
                b.extend_from_slice(&x.to_le_bytes());
            }
        };
        arr16(&mut b, &ops);
        arr16(&mut b, &[]);
        arr16(&mut b, &[prop::DEVICE_FRIENDLY_NAME]);
        arr16(&mut b, &[]);
        arr16(&mut b, &[]);
        ptp::put_string(&mut b, "Google");
        ptp::put_string(&mut b, "Pixel 9");
        ptp::put_string(&mut b, "1.0");
        ptp::put_string(&mut b, "SERIAL123");
        b
    }

    fn object_info(o: &Obj) -> Vec<u8> {
        let mut b = Vec::new();
        b.extend_from_slice(&o.storage.to_le_bytes());
        b.extend_from_slice(&(if o.folder { ptp::FORMAT_ASSOCIATION } else { ptp::FORMAT_UNDEFINED }).to_le_bytes());
        b.extend_from_slice(&0u16.to_le_bytes());
        b.extend_from_slice(&u32::try_from(State::size(o)).unwrap_or(u32::MAX).to_le_bytes());
        b.extend_from_slice(&0u16.to_le_bytes());
        for _ in 0..6 {
            b.extend_from_slice(&0u32.to_le_bytes());
        }
        b.extend_from_slice(&o.parent.to_le_bytes());
        b.extend_from_slice(&0u16.to_le_bytes());
        b.extend_from_slice(&0u32.to_le_bytes());
        b.extend_from_slice(&0u32.to_le_bytes());
        ptp::put_string(&mut b, &o.name);
        ptp::put_string(&mut b, "");
        ptp::put_string(&mut b, "20261129T221500Z");
        ptp::put_string(&mut b, "");
        b
    }

    fn command(&self, code: u16, tid: u32, p: Vec<u32>, data: Option<Vec<u8>>) {
        let mut st = self.state.lock().unwrap();
        st.ops.push(code);
        let arg = |i: usize| p.get(i).copied().unwrap_or(0);
        let ok = |d: Option<Vec<u8>>, params: &[u32]| (rc::OK, d, params.to_vec());
        let no = |c: u16| (c, None, Vec::new());
        let (rcode, d, params) = match code {
            op::GET_DEVICE_INFO => ok(Some(Self::device_info(&st)), &[]),
            op::OPEN_SESSION => {
                if st.open_session {
                    no(rc::SESSION_ALREADY_OPEN)
                } else {
                    st.open_session = true;
                    ok(None, &[])
                }
            }
            op::CLOSE_SESSION => {
                st.open_session = false;
                ok(None, &[])
            }
            op::GET_STORAGE_IDS => {
                let ids: Vec<u32> = if st.locked { Vec::new() } else { st.storages.iter().map(|s| s.0).collect() };
                let mut b = (ids.len() as u32).to_le_bytes().to_vec();
                for i in ids {
                    b.extend_from_slice(&i.to_le_bytes());
                }
                ok(Some(b), &[])
            }
            op::GET_STORAGE_INFO => match st.storages.iter().find(|s| s.0 == arg(0)) {
                Some((_, desc)) => {
                    let mut b = Vec::new();
                    b.extend_from_slice(&3u16.to_le_bytes());
                    b.extend_from_slice(&2u16.to_le_bytes());
                    b.extend_from_slice(&0u16.to_le_bytes());
                    b.extend_from_slice(&(256u64 << 30).to_le_bytes());
                    b.extend_from_slice(&(100u64 << 30).to_le_bytes());
                    b.extend_from_slice(&u32::MAX.to_le_bytes());
                    ptp::put_string(&mut b, desc);
                    ptp::put_string(&mut b, "");
                    ok(Some(b), &[])
                }
                None => no(rc::INVALID_STORAGE_ID),
            },
            op::GET_OBJECT_HANDLES => {
                let (storage, parent) = (arg(0), arg(2));
                let unknown_parent = parent != 0 && parent != ptp::ROOT && !st.objects.contains_key(&parent);
                if (parent == ptp::ROOT && st.refuse_root) || unknown_parent {
                    no(rc::INVALID_OBJECT_HANDLE)
                } else {
                    let hs: Vec<u32> = st
                        .objects
                        .iter()
                        .filter(|(_, o)| o.storage == storage && (parent == 0 || o.parent == if parent == ptp::ROOT { 0 } else { parent }))
                        .map(|(h, _)| *h)
                        .collect();
                    let mut b = (hs.len() as u32).to_le_bytes().to_vec();
                    for h in hs {
                        b.extend_from_slice(&h.to_le_bytes());
                    }
                    ok(Some(b), &[])
                }
            }
            op::GET_OBJECT_INFO => match st.objects.get(&arg(0)) {
                Some(o) => ok(Some(Self::object_info(o)), &[]),
                None => no(rc::INVALID_OBJECT_HANDLE),
            },
            op::GET_OBJECT_PROP_VALUE if st.no_props => no(rc::OPERATION_NOT_SUPPORTED),
            op::GET_OBJECT_PROP_VALUE => match (st.objects.get(&arg(0)), arg(1) as u16) {
                (Some(o), prop::OBJECT_SIZE) => ok(Some(State::size(o).to_le_bytes().to_vec()), &[]),
                (Some(_), _) => no(rc::INVALID_OBJECT_PROP_CODE),
                (None, _) => no(rc::INVALID_OBJECT_HANDLE),
            },
            op::GET_OBJECT_PROP_LIST => {
                let (parent, code) = (arg(0), arg(2) as u16);
                let kids: Vec<(u32, Obj)> = st.objects.iter().filter(|(_, o)| o.parent == parent).map(|(h, o)| (*h, o.clone())).collect();
                let mut b = (kids.len() as u32).to_le_bytes().to_vec();
                for (h, o) in kids {
                    b.extend_from_slice(&h.to_le_bytes());
                    b.extend_from_slice(&code.to_le_bytes());
                    match code {
                        prop::OBJECT_FILE_NAME => {
                            b.extend_from_slice(&0xFFFFu16.to_le_bytes());
                            ptp::put_string(&mut b, &o.name);
                        }
                        prop::OBJECT_FORMAT => {
                            b.extend_from_slice(&4u16.to_le_bytes());
                            b.extend_from_slice(&(if o.folder { ptp::FORMAT_ASSOCIATION } else { ptp::FORMAT_UNDEFINED }).to_le_bytes());
                        }
                        prop::OBJECT_SIZE => {
                            b.extend_from_slice(&8u16.to_le_bytes());
                            b.extend_from_slice(&State::size(&o).to_le_bytes());
                        }
                        _ => {
                            b.extend_from_slice(&0xFFFFu16.to_le_bytes());
                            ptp::put_string(&mut b, "20261129T221500Z");
                        }
                    }
                }
                ok(Some(b), &[])
            }
            op::GET_DEVICE_PROP_VALUE => {
                let mut b = Vec::new();
                ptp::put_string(&mut b, &st.friendly);
                ok(Some(b), &[])
            }
            op::GET_PARTIAL_OBJECT_64 | op::GET_PARTIAL_OBJECT => {
                let (h, off, len) = if code == op::GET_PARTIAL_OBJECT_64 { (arg(0), u64::from(arg(1)) | (u64::from(arg(2)) << 32), arg(3)) } else { (arg(0), u64::from(arg(1)), arg(2)) };
                match st.objects.get(&h) {
                    Some(o) => {
                        let start = (off as usize).min(o.data.len());
                        let end = (start + len as usize).min(o.data.len());
                        ok(Some(o.data[start..end].to_vec()), &[(end - start) as u32])
                    }
                    None => no(rc::INVALID_OBJECT_HANDLE),
                }
            }
            op::SEND_OBJECT_INFO => {
                let info = ObjectInfo::parse(data.as_deref().unwrap_or_default()).expect("object info");
                let parent = if arg(1) == ptp::ROOT { 0 } else { arg(1) };
                if parent != 0 && !st.objects.get(&parent).is_some_and(|o| o.folder) {
                    no(rc::INVALID_PARENT_OBJECT)
                } else {
                    let h = st.next;
                    st.next += 1;
                    let storage = arg(0);
                    let folder = info.is_folder();
                    st.objects.insert(h, Obj { storage, parent, name: info.name, folder, data: Vec::new(), fake_size: None });
                    *self.send_target.lock().unwrap() = (!folder).then_some(h);
                    ok(None, &[storage, parent, h])
                }
            }
            op::SEND_OBJECT => match self.send_target.lock().unwrap().take() {
                Some(h) => {
                    if let Some(o) = st.objects.get_mut(&h) {
                        o.data = data.unwrap_or_default();
                    }
                    ok(None, &[])
                }
                None => no(rc::GENERAL_ERROR),
            },
            op::DELETE_OBJECT => {
                if st.objects.contains_key(&arg(0)) {
                    st.remove_tree(arg(0));
                    ok(None, &[])
                } else {
                    no(rc::INVALID_OBJECT_HANDLE)
                }
            }
            op::SET_OBJECT_PROP_VALUE => {
                let name = Cursor::new(data.as_deref().unwrap_or_default()).string().unwrap_or_default();
                match st.objects.get_mut(&arg(0)) {
                    Some(o) if arg(1) as u16 == prop::OBJECT_FILE_NAME => {
                        o.name = name;
                        ok(None, &[])
                    }
                    Some(_) => no(rc::INVALID_OBJECT_PROP_CODE),
                    None => no(rc::INVALID_OBJECT_HANDLE),
                }
            }
            op::MOVE_OBJECT => {
                let parent = if arg(2) == ptp::ROOT { 0 } else { arg(2) };
                match st.objects.get_mut(&arg(0)) {
                    Some(o) => {
                        o.parent = parent;
                        o.storage = arg(1);
                        ok(None, &[])
                    }
                    None => no(rc::INVALID_OBJECT_HANDLE),
                }
            }
            op::BEGIN_EDIT_OBJECT if st.edits_ext => {
                st.edits.insert(arg(0));
                ok(None, &[])
            }
            op::END_EDIT_OBJECT if st.edits_ext => {
                if st.edits.remove(&arg(0)) { ok(None, &[]) } else { no(rc::GENERAL_ERROR) }
            }
            op::TRUNCATE_OBJECT if st.edits_ext => {
                let len = u64::from(arg(1)) | (u64::from(arg(2)) << 32);
                let editing = st.edits.contains(&arg(0));
                match st.objects.get_mut(&arg(0)) {
                    Some(o) if editing => {
                        o.data.truncate(len as usize);
                        ok(None, &[])
                    }
                    _ => no(rc::GENERAL_ERROR),
                }
            }
            op::SEND_PARTIAL_OBJECT if st.edits_ext => {
                let off = (u64::from(arg(1)) | (u64::from(arg(2)) << 32)) as usize;
                let editing = st.edits.contains(&arg(0));
                let bytes = data.unwrap_or_default();
                match st.objects.get_mut(&arg(0)) {
                    Some(o) if editing => {
                        if o.data.len() < off + bytes.len() {
                            o.data.resize(off + bytes.len(), 0);
                        }
                        o.data[off..off + bytes.len()].copy_from_slice(&bytes);
                        ok(None, &[])
                    }
                    _ => no(rc::GENERAL_ERROR),
                }
            }
            _ => no(rc::OPERATION_NOT_SUPPORTED),
        };
        drop(st);
        self.reply(code, tid, d, rcode, &params);
    }
}

/// Operations with a data phase from the host.
fn sends_data(code: u16) -> bool {
    matches!(code, op::SEND_OBJECT_INFO | op::SEND_OBJECT | op::SET_OBJECT_PROP_VALUE | op::SEND_PARTIAL_OBJECT)
}

impl Transport for Fake {
    fn send(&mut self, c: &[u8]) -> io::Result<()> {
        let (_, kind, code, tid) = ptp::parse_header(c)?;
        let payload = c[HEADER..].to_vec();
        match kind {
            ptp::TYPE_COMMAND => {
                let params: Vec<u32> = payload.as_chunks::<4>().0.iter().map(|x| u32::from_le_bytes(*x)).collect();
                if sends_data(code) {
                    *self.pending.lock().unwrap() = Some((code, tid, params));
                } else {
                    self.command(code, tid, params, None);
                }
            }
            ptp::TYPE_DATA => {
                let (code, tid, params) = self.pending.lock().unwrap().take().ok_or_else(|| ptp::malformed("data without a command"))?;
                self.command(code, tid, params, Some(payload));
            }
            _ => return Err(ptp::malformed("unexpected container from the host")),
        }
        Ok(())
    }

    fn recv(&mut self) -> io::Result<Container> {
        self.queue.lock().unwrap().pop_front().ok_or_else(|| io::Error::new(io::ErrorKind::TimedOut, "nothing to receive"))
    }

    fn drain(&mut self) {
        if !self.state.lock().unwrap().no_drain {
            self.queue.lock().unwrap().clear();
        }
    }
}
