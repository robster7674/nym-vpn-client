//            DO WHAT THE FUCK YOU WANT TO PUBLIC LICENSE
//                    Version 2, December 2004
//
// Copyleft (ↄ) meh. <meh@schizofreni.co> | http://meh.schizofreni.co
//
// Everyone is permitted to copy and distribute verbatim or modified
// copies of this license document, and changing it is allowed as long
// as the name is changed.
//
//            DO WHAT THE FUCK YOU WANT TO PUBLIC LICENSE
//   TERMS AND CONDITIONS FOR COPYING, DISTRIBUTION AND MODIFICATION
//
//  0. You just DO WHAT THE FUCK YOU WANT TO.

//! Linux specific functionality.

pub mod sys;

mod device;
pub use self::device::Device;

use crate::configuration::Configuration;
use crate::error::Result;

/// FreeBSD-only interface configuration.
#[derive(Copy, Clone, Default, Debug)]
pub struct PlatformConfig {
    pub(crate) packet_information: bool,
}

impl PlatformConfig {
    /// Enable or disable the 4-byte address family header (`TUNSIFHEAD`) on each packet.
    ///
    /// Without it, a FreeBSD tun device carries only IPv4: other packets are dropped. With it,
    /// the header is added on send and removed on receive, so the packets seen by the caller are
    /// the same either way. Off by default. The mode is set on the device whichever way, so a
    /// device left in the other mode by an earlier user is reset.
    pub fn packet_information(&mut self, value: bool) -> &mut Self {
        self.packet_information = value;
        self
    }
}

/// Create a TUN device with the given name.
pub fn create(configuration: &Configuration) -> Result<Device> {
    Device::new(configuration)
}
