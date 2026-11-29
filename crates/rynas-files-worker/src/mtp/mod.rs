//! MTP devices (phones, cameras, players on USB) in the file manager.
//!
//! - [`ptp`]: the containers and datasets of the protocol;
//! - [`usb`]: the bulk transfers that carry them (nusb, the device handed over as an open
//!   descriptor);
//! - [`session`]: transactions and operations;
//! - [`device`]: paths over handles, with a cache, and writing by editing in place;
//! - [`broker`]: the process that holds a device's session for every worker (one per
//!   device, started by rynasd, without access to files);
//! - [`proto`]: what workers and brokers say to each other.
//!
//! The file manager's side is [`crate::remote::mtp`]: a device is a connection like a
//! server, listed by rynasd while it is plugged in.

pub mod broker;
pub mod device;
pub mod proto;
pub mod ptp;
pub mod session;
pub mod usb;

#[cfg(test)]
mod fake;
#[cfg(test)]
mod tests;

pub use crate::remote::plain_name;
