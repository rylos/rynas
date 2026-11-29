//! The device model and the broker against the fake phone of [`super::fake`].

use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::sync::{Arc, mpsc};

use super::device::{self, Device};
use super::fake::{Fake, State};
use super::ptp::op;
use super::session::Session;
use crate::remote::Fs;

const DATE: i64 = 1_795_990_500;

fn p(parts: &[&str]) -> Vec<String> {
    parts.iter().map(|s| s.to_string()).collect()
}

fn device(state: State) -> (Device<Fake>, Fake) {
    let fake = Fake::new(state);
    let s = Session::open(fake.clone()).expect("session");
    (Device::new(s, |_| None), fake)
}

fn errno(e: std::io::Error) -> i32 {
    super::proto::errno_of(&e).expect("an error number")
}

#[test]
fn storages_folders_and_a_big_folder_in_few_requests() {
    let mut st = State::android();
    let dcim = st.add(0, "DCIM", true, b"");
    let cam = st.add(dcim, "Camera", true, b"");
    for i in 0..12 {
        st.add(cam, &format!("IMG_{i:04}.jpg"), false, &vec![b'x'; 100 + i]);
    }
    let (mut d, fake) = device(st);
    assert_eq!(d.display_name(), "Pixel di prova");
    let top = d.list(&[]).unwrap();
    assert_eq!(top.iter().map(|e| e.name.as_str()).collect::<Vec<_>>(), ["Internal storage"]);
    assert_eq!(d.list(&p(&["Internal storage"])).unwrap().iter().map(|e| (e.name.as_str(), e.dir)).collect::<Vec<_>>(), [("DCIM", true)]);
    assert!(d.stat(&p(&["Internal storage", "DCIM", "Camera"])).unwrap().dir);
    fake.state.lock().unwrap().ops.clear();
    let photos = d.list(&p(&["Internal storage", "DCIM", "Camera"])).unwrap();
    assert_eq!(photos.len(), 12);
    assert!(photos.iter().all(|e| !e.dir && e.mtime == DATE));
    assert_eq!(photos.iter().find(|e| e.name == "IMG_0011.jpg").unwrap().size, 111);
    let ops = fake.state.lock().unwrap().ops.clone();
    assert!(!ops.contains(&op::GET_OBJECT_INFO), "the names came in one list per property: {ops:x?}");
    // a name with another case finds the same folder (a phone's memory ignores case)
    assert!(d.stat(&p(&["internal STORAGE", "dcim"])).unwrap().dir);
    assert_eq!(errno(d.stat(&p(&["Internal storage", "nope"])).unwrap_err()), libc::ENOENT);
    assert_eq!(errno(d.list(&p(&["Internal storage", "DCIM", "Camera", "IMG_0001.jpg"])).unwrap_err()), libc::ENOTDIR);
}

#[test]
fn writing_in_pieces_and_resuming() {
    let (mut d, fake) = device(State::android());
    let path = p(&["Internal storage", "a.bin"]);
    let h = d.create(&path).unwrap();
    d.write(h, 0, b"hello ").unwrap();
    d.write(h, 6, b"world").unwrap();
    d.close(h).unwrap();
    let (h, e) = d.open(&path).unwrap();
    assert_eq!(e.size, 11);
    assert_eq!(d.read(h, 6, 100).unwrap(), b"world");
    // a later piece goes on from where the last one stopped, what was after it cut away
    let h = d.reopen(&path, 5).unwrap();
    d.write(h, 5, b"!").unwrap();
    d.close(h).unwrap();
    let (h, _) = d.open(&path).unwrap();
    assert_eq!(d.read(h, 0, 100).unwrap(), b"hello!");
    assert_eq!(errno(d.write(h, 0, b"x").unwrap_err()), libc::EBADF, "only a file open for writing");
    assert_eq!(errno(d.reopen(&path, 99).unwrap_err()), libc::EINVAL);
    // a new file in the place of an old one replaces it
    let h = d.create(&path).unwrap();
    d.close(h).unwrap();
    assert_eq!(d.stat(&path).unwrap().size, 0);
    assert!(fake.state.lock().unwrap().edits.is_empty());
}

#[test]
fn folders_renames_moves_and_removal() {
    let (mut d, fake) = device(State::android());
    let s = "Internal storage";
    d.mkdir(&p(&[s, "A"])).unwrap();
    assert_eq!(errno(d.mkdir(&p(&[s, "a"])).unwrap_err()), libc::EEXIST);
    let h = d.create(&p(&[s, "x.txt"])).unwrap();
    d.write(h, 0, b"data").unwrap();
    d.close(h).unwrap();
    let h = d.create(&p(&[s, "y.txt"])).unwrap();
    d.close(h).unwrap();
    assert_eq!(errno(d.rename(&p(&[s, "x.txt"]), &p(&[s, "Y.TXT"])).unwrap_err()), libc::EEXIST, "never over another file");
    d.rename(&p(&[s, "x.txt"]), &p(&[s, "A", "z.txt"])).unwrap();
    assert_eq!(d.stat(&p(&[s, "A", "z.txt"])).unwrap().size, 4);
    assert_eq!(errno(d.stat(&p(&[s, "x.txt"])).unwrap_err()), libc::ENOENT);
    // only the case changes: the same object
    d.rename(&p(&[s, "y.txt"]), &p(&[s, "Y.txt"])).unwrap();
    assert!(fake.state.lock().unwrap().objects.values().any(|o| o.name == "Y.txt"));
    assert_eq!(errno(d.rename(&p(&[s, "A"]), &p(&[s, "A", "B"])).unwrap_err()), libc::EINVAL, "a folder into itself");
    assert_eq!(errno(d.remove(&p(&[s, "A"]), true).unwrap_err()), libc::ENOTEMPTY, "the phone would delete it all");
    assert_eq!(errno(d.remove(&p(&[s, "A"]), false).unwrap_err()), libc::EISDIR);
    d.remove(&p(&[s, "A", "z.txt"]), false).unwrap();
    d.remove(&p(&[s, "A"]), true).unwrap();
    assert_eq!(d.list(&p(&[s])).unwrap().len(), 1);
    assert_eq!(d.space(&p(&[s])).unwrap(), (100 << 30, 256 << 30));
}

#[test]
fn a_locked_phone_shows_no_storage() {
    let mut st = State::android();
    st.locked = true;
    let (mut d, fake) = device(st);
    assert_eq!(errno(d.list(&[]).unwrap_err()), device::NO_STORAGE);
    assert_eq!(errno(d.stat(&p(&["Internal storage"])).unwrap_err()), device::NO_STORAGE);
    // unlocked: there at the next look
    fake.state.lock().unwrap().locked = false;
    assert_eq!(d.list(&[]).unwrap().len(), 1);
}

#[test]
fn a_device_that_refuses_the_top_listing_and_one_without_extras() {
    let mut st = State::android();
    let dcim = st.add(0, "DCIM", true, b"");
    st.add(dcim, "inside.jpg", false, b"1");
    st.add(0, "top.txt", false, b"22");
    st.refuse_root = true;
    st.prop_list = false;
    st.edits_ext = false;
    let (mut d, _) = device(st);
    let mut names: Vec<String> = d.list(&p(&["Internal storage"])).unwrap().into_iter().map(|e| e.name).collect();
    names.sort();
    assert_eq!(names, ["DCIM", "top.txt"], "only what is at the top");
    let (h, e) = d.open(&p(&["Internal storage", "top.txt"])).unwrap();
    assert_eq!((d.read(h, 0, 10).unwrap(), e.size), (b"22".to_vec(), 2));
    // without Android's editing operations it is read-only
    assert!(!d.writable());
    assert_eq!(errno(d.create(&p(&["Internal storage", "new.txt"])).unwrap_err()), libc::EROFS);
    assert_eq!(errno(d.remove(&p(&["Internal storage", "top.txt"]), false).unwrap_err()), libc::EROFS);
}

#[test]
fn sizes_over_4_gib_and_names() {
    let mut st = State::android();
    let h = st.add(0, "film.mkv", false, b"");
    st.objects.get_mut(&h).unwrap().fake_size = Some(5 << 30);
    st.friendly = String::new();
    st.open_session = true;
    let (mut d, _) = device(st);
    assert_eq!(d.stat(&p(&["Internal storage", "film.mkv"])).unwrap().size, 5 << 30);
    assert_eq!(d.display_name(), "Google Pixel 9", "maker and model without a name of its own");
}

/// A worker's `Fs` over a socket to a broker's threads, as in production but for the USB.
#[test]
fn the_file_manager_side_through_the_broker() {
    let mut st = State::android();
    st.add(0, "Music", true, b"");
    let fake = Fake::new(st);
    let state = fake.state.clone();
    let (ours, theirs) = UnixStream::pair().unwrap();
    std::thread::spawn(move || {
        let mut d = Device::new(Session::open(fake).unwrap(), |_| None);
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || super::broker::client(theirs, tx));
        super::broker::serve(&mut d, rx);
    });
    let fs = crate::remote::mtp::Mtp::over(Arc::new(crate::remote::mtp::Client::new(ours).unwrap()));
    assert!(fs.is_top(&[]));
    assert_eq!(fs.list(&[]).unwrap()[0].name, "Internal storage");
    let song = p(&["Internal storage", "Music", "song.flac"]);
    let big: Vec<u8> = (0..(5 << 20)).map(|i| (i % 251) as u8).collect();
    let mut w = fs.writer(&song, None).unwrap();
    w.write_all(&big).unwrap();
    w.finish().unwrap();
    let mut r = fs.reader(&song).unwrap();
    assert_eq!(r.len(), big.len() as u64);
    let mut back = Vec::new();
    r.read_to_end(&mut back).unwrap();
    assert!(back == big, "the same bytes back");
    // a writer that goes away without finishing still ends the edit on the phone
    let w = fs.writer(&p(&["Internal storage", "half.bin"]), None).unwrap();
    drop(w);
    assert!(state.lock().unwrap().edits.is_empty());
    let e = fs.mkdir(&p(&["Internal storage", "Music"])).unwrap_err();
    assert_eq!(e.raw_os_error(), Some(libc::EEXIST));
    fs.remove(&song, false).unwrap();
    assert_eq!(fs.stat(&song).unwrap_err().raw_os_error(), Some(libc::ENOENT));
    assert_eq!(fs.space(&p(&["Internal storage"])), Some((100 << 30, 256 << 30)));
}
