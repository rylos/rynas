//! A small MQTT 3.1.1 broker for the tests: connect (with the last will kept), publish (QoS 0
//! and 1, retained messages kept), subscribe with wildcards (retained ones delivered),
//! unsubscribe, ping, disconnect. Every publish it receives is logged; [`Broker::kill`] cuts
//! every connection as a network failure would (the wills go out).

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::{Bytes, BytesMut};
use rumqttc::{ConnAck, ConnectReturnCode, LastWill, Packet, PubAck, Publish, QoS, SubAck, SubscribeReasonCode, UnsubAck, matches};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::{Notify, mpsc};
use tokio::task::JoinHandle;

const MAX: usize = 32 << 20;

/// One message as the broker received it.
#[derive(Debug, Clone)]
pub struct Logged {
    pub topic: String,
    pub payload: Bytes,
    pub retain: bool,
}

struct Conn {
    tx: mpsc::UnboundedSender<Packet>,
    filters: Vec<String>,
    will: Option<LastWill>,
    tasks: Vec<JoinHandle<()>>,
}

#[derive(Default)]
struct State {
    retained: HashMap<String, Bytes>,
    conns: HashMap<u64, Conn>,
    log: Vec<Logged>,
    next: u64,
    disconnects: u32,
}

#[derive(Clone)]
pub struct Broker {
    pub port: u16,
    state: Arc<Mutex<State>>,
    changed: Arc<Notify>,
}

impl Broker {
    pub async fn start() -> Broker {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = l.local_addr().unwrap().port();
        let b = Broker { port, state: Arc::default(), changed: Arc::default() };
        let me = b.clone();
        tokio::spawn(async move {
            while let Ok((s, _)) = l.accept().await {
                me.serve(s);
            }
        });
        b
    }

    fn serve(&self, s: tokio::net::TcpStream) {
        let (mut rd, mut wr) = s.into_split();
        let (tx, mut rx) = mpsc::unbounded_channel::<Packet>();
        let id = {
            let mut st = self.state.lock().unwrap();
            st.next += 1;
            st.next
        };
        let writer = tokio::spawn(async move {
            while let Some(p) = rx.recv().await {
                let mut b = BytesMut::new();
                p.write(&mut b, MAX).unwrap();
                if wr.write_all(&b).await.is_err() {
                    break;
                }
            }
        });
        let me = self.clone();
        let reader = tokio::spawn(async move {
            let mut buf = BytesMut::new();
            let clean = loop {
                let p = match Packet::read(&mut buf, MAX) {
                    Ok(p) => p,
                    Err(rumqttc::Error::InsufficientBytes(_)) => {
                        let mut chunk = [0u8; 65536];
                        match rd.read(&mut chunk).await {
                            Ok(0) | Err(_) => break false,
                            Ok(n) => {
                                buf.extend_from_slice(&chunk[..n]);
                                continue;
                            }
                        }
                    }
                    Err(_) => break false,
                };
                if !me.packet(id, p) {
                    break true;
                }
            };
            me.closed(id, clean);
        });
        self.state.lock().unwrap().conns.insert(id, Conn { tx, filters: Vec::new(), will: None, tasks: vec![writer, reader] });
    }

    fn send(st: &State, id: u64, p: Packet) {
        if let Some(c) = st.conns.get(&id) {
            let _ = c.tx.send(p);
        }
    }

    /// Handles a packet; `false` on a disconnect.
    fn packet(&self, id: u64, p: Packet) -> bool {
        let mut st = self.state.lock().unwrap();
        match p {
            Packet::Connect(c) => {
                if let Some(conn) = st.conns.get_mut(&id) {
                    conn.will = c.last_will;
                }
                Self::send(&st, id, Packet::ConnAck(ConnAck::new(ConnectReturnCode::Success, false)));
            }
            Packet::Publish(p) => {
                if p.qos == QoS::AtLeastOnce {
                    Self::send(&st, id, Packet::PubAck(PubAck::new(p.pkid)));
                }
                Self::route(&mut st, &p.topic, p.payload.clone(), p.retain);
            }
            Packet::Subscribe(s) => {
                let mut codes = Vec::new();
                for f in s.filters {
                    codes.push(SubscribeReasonCode::Success(QoS::AtMostOnce));
                    let retained: Vec<(String, Bytes)> = st.retained.iter().filter(|(t, _)| matches(t, &f.path)).map(|(t, v)| (t.clone(), v.clone())).collect();
                    if let Some(c) = st.conns.get_mut(&id) {
                        c.filters.push(f.path);
                    }
                    for (t, v) in retained {
                        let mut p = Publish::new(t, QoS::AtMostOnce, v.to_vec());
                        p.retain = true;
                        Self::send(&st, id, Packet::Publish(p));
                    }
                }
                Self::send(&st, id, Packet::SubAck(SubAck::new(s.pkid, codes)));
            }
            Packet::Unsubscribe(u) => {
                if let Some(c) = st.conns.get_mut(&id) {
                    c.filters.retain(|f| !u.topics.contains(f));
                }
                Self::send(&st, id, Packet::UnsubAck(UnsubAck::new(u.pkid)));
            }
            Packet::PingReq => Self::send(&st, id, Packet::PingResp),
            Packet::Disconnect => {
                st.disconnects += 1;
                return false;
            }
            _ => {}
        }
        drop(st);
        self.changed.notify_waiters();
        true
    }

    fn route(st: &mut State, topic: &str, payload: Bytes, retain: bool) {
        st.log.push(Logged { topic: topic.to_string(), payload: payload.clone(), retain });
        if retain {
            if payload.is_empty() {
                st.retained.remove(topic);
            } else {
                st.retained.insert(topic.to_string(), payload.clone());
            }
        }
        for c in st.conns.values() {
            if c.filters.iter().any(|f| matches(topic, f)) {
                let _ = c.tx.send(Packet::Publish(Publish::new(topic, QoS::AtMostOnce, payload.to_vec())));
            }
        }
    }

    fn closed(&self, id: u64, clean: bool) {
        let mut st = self.state.lock().unwrap();
        if let Some(c) = st.conns.remove(&id)
            && !clean
            && let Some(w) = c.will
        {
            Self::route(&mut st, &w.topic, w.message, w.retain);
        }
        drop(st);
        self.changed.notify_waiters();
    }

    /// Cuts every connection without a disconnect: the wills go out.
    pub fn kill(&self) {
        let ids: Vec<u64> = self.state.lock().unwrap().conns.keys().copied().collect();
        for id in ids {
            let c = self.state.lock().unwrap().conns.get_mut(&id).map(|c| std::mem::take(&mut c.tasks));
            for t in c.unwrap_or_default() {
                t.abort();
            }
            self.closed(id, false);
        }
    }

    /// A message from another client (Home Assistant).
    pub fn inject(&self, topic: &str, payload: &[u8], retain: bool) {
        Self::route(&mut self.state.lock().unwrap(), topic, Bytes::copy_from_slice(payload), retain);
        self.changed.notify_waiters();
    }

    pub fn retained(&self, topic: &str) -> Option<Bytes> {
        self.state.lock().unwrap().retained.get(topic).cloned()
    }

    pub fn log(&self) -> Vec<Logged> {
        self.state.lock().unwrap().log.clone()
    }

    pub fn count(&self, topic: &str) -> usize {
        self.state.lock().unwrap().log.iter().filter(|l| l.topic == topic).count()
    }

    pub fn disconnects(&self) -> u32 {
        self.state.lock().unwrap().disconnects
    }

    /// Waits up to `secs` for `f` to hold.
    pub async fn until(&self, secs: u64, what: &str, mut f: impl FnMut(&Broker) -> bool) {
        let end = tokio::time::Instant::now() + Duration::from_secs(secs);
        loop {
            let n = self.changed.notified();
            if f(self) {
                return;
            }
            if tokio::time::timeout_at(end, n).await.is_err() && !f(self) {
                panic!("timed out waiting for {what}; log: {:?}", self.log().iter().map(|l| &l.topic).collect::<Vec<_>>());
            }
        }
    }
}
