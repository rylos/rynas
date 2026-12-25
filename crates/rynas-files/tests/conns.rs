//! The connections' routes over a real store and a pretended SSH side: a process of its own,
//! since both are set once for the whole process.

use std::collections::HashMap;
use std::io;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, Ordering};

use rynas_files::conns::{self, Conn, Ssh};
use rynas_files::wire::{ApiError, Request};
use rynas_files::{conn_routes, store};
use serde_json::{Value, json};

/// How many times the servers changed their keys.
static KEYS: AtomicU32 = AtomicU32::new(1);
/// The connection deleted while the key of the server "slow" is learnt.
static GONE: Mutex<String> = Mutex::new(String::new());

struct Servers;

impl Ssh for Servers {
    fn server_key(&self, _: &str, conn: &Conn) -> io::Result<String> {
        if conn.host == "slow" {
            let id = GONE.lock().unwrap().clone();
            call("conns/delete", json!({ "id": id })).unwrap();
        }
        Ok(format!("{} {}", conn.host, KEYS.load(Ordering::Relaxed)))
    }
    fn new_key(&self, _: &str, _: &str) -> io::Result<(String, String)> {
        Err(io::Error::other("not here"))
    }
    fn import_key(&self, _: &str, _: &str, _: Option<&str>) -> Result<(String, String), String> {
        Err("not here".into())
    }
}

fn request(route: &str, body: &Value) -> Request {
    Request::in_memory("POST", route, HashMap::new(), body.to_string().into_bytes())
}

fn call(route: &str, body: Value) -> Result<Value, ApiError> {
    let mut out = Vec::new();
    conn_routes::conns(&request(route, &body), &mut out, "ann")?;
    let text = String::from_utf8(out).unwrap();
    Ok(serde_json::from_str(text.split_once("\r\n\r\n").unwrap().1).unwrap())
}

fn sftp(id: &str, host: &str, forget: bool) -> Value {
    json!({ "id": id, "name": "s", "kind": "sftp", "host": host, "user": "u", "password": "p", "forget_key": forget })
}

#[test]
fn a_saved_connection_has_the_key_of_its_server_and_the_others_stay_as_they_are() {
    let dir = tempfile::tempdir().unwrap();
    store::init(dir.path().join("files"));
    conns::set_ssh(Box::new(Servers));
    let save = |body: Value| call("conns/save", body).unwrap()["conn"].clone();
    let tested = |body: Value| conn_routes::test_conn(&request("conns/test", &body), "ann").unwrap().host_key;

    *GONE.lock().unwrap() = save(json!({ "name": "pc", "kind": "smb", "host": "pc" }))["id"].as_str().unwrap().to_string();
    // tested before it is saved: the server's key is learnt, not taken for a changed one
    assert_eq!(tested(sftp("", "one", false)), "one 1");
    let c = save(sftp("", "one", false));
    assert_eq!(c["host_key"], "one 1");
    let id = c["id"].as_str().unwrap();

    // the key changes: the one remembered counts until the user has it forgotten
    KEYS.store(2, Ordering::Relaxed);
    assert_eq!(save(sftp(id, "one", false))["host_key"], "one 1");
    assert_eq!(tested(sftp(id, "one", false)), "one 1");
    assert_eq!(tested(sftp(id, "one", true)), "one 2");
    assert_eq!(save(sftp(id, "one", true))["host_key"], "one 2");
    // another server under the same connection: its own key, not the old server's
    assert_eq!(save(sftp(id, "two", false))["host_key"], "two 2");

    // deleted while a server's key was learnt: not written back by the save that follows
    assert_eq!(conns::load("ann").len(), 2);
    save(sftp(id, "slow", false));
    let left = conns::load("ann");
    assert_eq!(left.iter().map(|c| (c.host.as_str(), c.password.as_str())).collect::<Vec<_>>(), [("slow", "p")]);

    // a store that cannot be read is left alone, not replaced by the connection just made
    let file = dir.path().join("files/ann/conns.json");
    std::fs::write(&file, "[{\"id\"").unwrap();
    assert!(call("conns/save", sftp("", "one", false)).is_err());
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "[{\"id\"");
}
