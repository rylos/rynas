//! The USB side of MTP: one container out, one container in, over the bulk endpoints of the
//! device's MTP interface ([`Usb`]); tests talk to a fake device through the same
//! [`Transport`].

use std::io;
use std::os::fd::OwnedFd;
use std::time::Duration;

use nusb::MaybeFuture;
use nusb::transfer::{Buffer, Bulk, In, Out};

use super::ptp::{self, Container, HEADER};

/// Moves whole containers.
pub trait Transport: Send {
    /// Sends a container: its header and everything after it.
    fn send(&mut self, container: &[u8]) -> io::Result<()>;
    /// Receives the next container, whole.
    fn recv(&mut self) -> io::Result<Container>;
    /// Reads and drops whatever the device still sends (the rest of a transaction that a
    /// timeout, or a broker that ended, cut short) until it has been quiet for a moment, so
    /// the next container read answers the next command.
    fn drain(&mut self) {}
}

/// How long the device must send nothing for a drain to end.
const DRAIN_QUIET: Duration = Duration::from_millis(300);

/// The most a drain reads: a device that never stops sending is left to fail the
/// transactions after it.
const DRAIN_MAX: usize = 64 << 20;

/// How long one transfer may take before the device is taken for stuck: long enough for a
/// phone that writes a big piece to slow flash, or that waits for its owner to allow access.
pub const TRANSFER_TIMEOUT: Duration = Duration::from_secs(60);

/// What one IN transfer asks for at most (a multiple of every packet size).
const IN_CHUNK: usize = 1 << 20;

/// A data phase never grows past this: the pieces rynas asks for are smaller, and a device
/// that announces more is not believed.
pub const MAX_CONTAINER: usize = 64 << 20;

pub struct Usb {
    out: nusb::Endpoint<Bulk, Out>,
    inp: nusb::Endpoint<Bulk, In>,
    out_packet: usize,
    /// the interface stays claimed while this lives
    _iface: nusb::Interface,
}

impl Usb {
    /// Takes the device behind `fd` (an open `/dev/bus/usb/BBB/DDD`, handed over by rynasd) and
    /// claims its interface `number`, which must have a bulk endpoint each way.
    pub fn open(fd: OwnedFd, number: u8) -> io::Result<Self> {
        let dev = nusb::Device::from_fd(fd).wait().map_err(io::Error::other)?;
        let cfg = dev.active_configuration().map_err(io::Error::other)?;
        let alt = cfg.interface_alt_settings().find(|a| a.interface_number() == number).ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no such USB interface"))?;
        let (mut out_ep, mut in_ep) = (None, None);
        for ep in alt.endpoints() {
            if ep.transfer_type() != nusb::descriptors::TransferType::Bulk {
                continue;
            }
            match ep.direction() {
                nusb::transfer::Direction::In => in_ep = in_ep.or(Some(ep.address())),
                nusb::transfer::Direction::Out => out_ep = out_ep.or(Some(ep.address())),
            }
        }
        let (Some(out_addr), Some(in_addr)) = (out_ep, in_ep) else {
            return Err(io::Error::new(io::ErrorKind::NotFound, "the MTP interface has no bulk endpoints"));
        };
        let iface = dev.detach_and_claim_interface(number).wait().map_err(io::Error::other)?;
        let out = iface.endpoint::<Bulk, Out>(out_addr).map_err(io::Error::other)?;
        let inp = iface.endpoint::<Bulk, In>(in_addr).map_err(io::Error::other)?;
        let out_packet = out.max_packet_size().max(1);
        Ok(Self { out, inp, out_packet, _iface: iface })
    }

    fn transfer_in(&mut self) -> io::Result<Vec<u8>> {
        let size = IN_CHUNK - IN_CHUNK % self.inp.max_packet_size().max(1);
        let c = self.inp.transfer_blocking(Buffer::new(size), TRANSFER_TIMEOUT);
        c.status.map_err(timed_out)?;
        let mut v = c.buffer.into_vec();
        v.truncate(c.actual_len);
        Ok(v)
    }
}

/// A transfer the timeout cancelled says so.
fn timed_out(e: nusb::transfer::TransferError) -> io::Error {
    match e {
        nusb::transfer::TransferError::Cancelled => io::Error::new(io::ErrorKind::TimedOut, "the device did not answer in time"),
        nusb::transfer::TransferError::Disconnected => io::Error::from_raw_os_error(libc::ENODEV),
        e => io::Error::from(e),
    }
}

impl Transport for Usb {
    fn send(&mut self, container: &[u8]) -> io::Result<()> {
        let c = self.out.transfer_blocking(Buffer::from(container.to_vec()), TRANSFER_TIMEOUT);
        c.status.map_err(timed_out)?;
        // a container that fills its last packet ends with a packet of nothing
        if container.len().is_multiple_of(self.out_packet) {
            let c = self.out.transfer_blocking(Buffer::from(Vec::<u8>::new()), TRANSFER_TIMEOUT);
            c.status.map_err(timed_out)?;
        }
        Ok(())
    }

    fn recv(&mut self) -> io::Result<Container> {
        // a packet of nothing left from the end of the last container is no container
        let mut first = self.transfer_in()?;
        let mut empty = 0;
        while first.is_empty() {
            empty += 1;
            if empty > 3 {
                return Err(ptp::malformed("empty transfers only"));
            }
            first = self.transfer_in()?;
        }
        let (len, kind, code, transaction) = ptp::parse_header(&first)?;
        let mut payload = first.split_off(HEADER);
        if len == u32::MAX {
            // over 4 GiB: until a transfer ends short (never asked for by rynas, read anyway)
            loop {
                let more = self.transfer_in()?;
                let short = more.len() < IN_CHUNK - IN_CHUNK % self.inp.max_packet_size().max(1);
                payload.extend_from_slice(&more);
                if short || payload.len() > MAX_CONTAINER {
                    break;
                }
            }
        } else {
            let want = len as usize - HEADER;
            if want > MAX_CONTAINER {
                return Err(ptp::malformed("container too large"));
            }
            // a header sent in a packet of its own (some devices do) is followed by the rest
            while payload.len() < want {
                let more = self.transfer_in()?;
                if more.is_empty() {
                    break;
                }
                payload.extend_from_slice(&more);
            }
            if payload.len() < want {
                return Err(ptp::malformed("container shorter than its length"));
            }
            payload.truncate(want);
        }
        Ok(Container { kind, code, transaction, payload })
    }

    fn drain(&mut self) {
        let size = IN_CHUNK - IN_CHUNK % self.inp.max_packet_size().max(1);
        let mut dropped = 0;
        while dropped < DRAIN_MAX {
            let c = self.inp.transfer_blocking(Buffer::new(size), DRAIN_QUIET);
            // quiet (the timeout cancelled the transfer), or gone: what follows is fresh
            if c.status.is_err() {
                break;
            }
            dropped += c.actual_len.max(1);
        }
    }
}
